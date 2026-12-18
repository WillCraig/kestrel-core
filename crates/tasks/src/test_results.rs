//! Structured test results: per-test pass/fail for Gradle runs.
//!
//! The problem matchers in [`crate::problems`] turn *failure* output
//! into diagnostics, but a test run is more than its failures: the
//! shell wants the whole list — every test, its outcome, and for a
//! failure the message and the `file:line` it anchors to. This module
//! is that list, from the two shapes a Gradle (Advent of Code) run
//! produces:
//!
//! | Source | Entry point |
//! |---|---|
//! | JUnit XML reports (`build/test-results/test/TEST-*.xml`, also Surefire's shape) | [`parse_junit_xml`] |
//! | Gradle console test events (`Day01Test > part1() PASSED`, with the failure detail printed under `FAILED` lines) | [`parse_gradle_console_tests`] |
//!
//! Both parsers are total: console parsing never panics and accepts
//! any text (lines that are not test events are ignored); the XML
//! parser is hand-rolled (no new dependency) and reports malformed
//! input as a [`JUnitXmlError`] instead of panicking — report bytes
//! arrive from a remote host and are untrusted. The parser is fuzzed
//! (`fuzz/fuzz_targets/junit_xml.rs`).
//!
//! Failing results convert to [`Problem`]s via
//! [`TestResult::problem`] / [`TestSuiteResult::problems`], anchored
//! at the first non-framework stack frame — the same anchor the
//! console problem matcher chooses for a JUnit failure, so the
//! problems panel and the test list agree.
//!
//! # Example
//!
//! ```
//! use kestrel_tasks::test_results::{parse_junit_xml, TestOutcome};
//!
//! let xml = "<testsuite name=\"Day01Test\" tests=\"1\">\
//!   <testcase name=\"part1()\" classname=\"aoc.Day01Test\"/>\
//!   </testsuite>";
//! let suites = parse_junit_xml(xml).unwrap();
//! assert_eq!(suites.len(), 1);
//! assert_eq!(suites[0].results[0].outcome, TestOutcome::Passed);
//! assert_eq!(suites[0].passed(), 1);
//! ```

use crate::problems::{
    is_framework_class, is_junit_summary_line, parse_java_frame_full, parse_junit_exception,
    strip_ansi, MatcherKind, Problem, Severity,
};

/// How a test ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TestOutcome {
    Passed,
    Failed,
    /// The test errored rather than failing an assertion (JUnit XML
    /// `<error>`; Gradle console has no distinct spelling, so console
    /// failures are always [`TestOutcome::Failed`]).
    Error,
    Skipped,
}

impl TestOutcome {
    /// Lowercase wire/UI spelling: `passed`, `failed`, `error`,
    /// `skipped`.
    pub fn as_str(self) -> &'static str {
        match self {
            TestOutcome::Passed => "passed",
            TestOutcome::Failed => "failed",
            TestOutcome::Error => "error",
            TestOutcome::Skipped => "skipped",
        }
    }

    /// Whether this outcome is a failure the problems panel should
    /// show (failed or errored).
    pub fn is_failure(self) -> bool {
        matches!(self, TestOutcome::Failed | TestOutcome::Error)
    }
}

/// Why a test failed or errored, when the runner reported detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestFailure {
    /// Failure message: the JUnit XML `message` attribute (or the
    /// exception line's message), or the console exception line.
    pub message: String,
    /// Exception class (FQCN), from the XML `type` attribute or the
    /// console exception line's head.
    pub type_name: Option<String>,
    /// Raw stack trace text, when reported (bounded by the parser).
    pub stack_trace: Option<String>,
    /// File of the first non-framework stack frame (bare file name
    /// as printed by the JVM), when a frame could be anchored.
    pub file: Option<String>,
    /// 1-based line of that frame.
    pub line: Option<u32>,
}

/// One test's result.
#[derive(Debug, Clone, PartialEq)]
pub struct TestResult {
    /// Test class FQCN (XML `classname`) or the console display
    /// prefix (`Day01Test`, or `Day01Test > nested` for nested
    /// classes). `None` when the runner printed no class.
    pub class_name: Option<String>,
    /// Test name as reported: `part1()` from XML, or the console
    /// segment after the last ` > `.
    pub name: String,
    pub outcome: TestOutcome,
    /// Wall-clock seconds, when the runner reported a time (JUnit
    /// XML `time` attributes; Gradle console events carry none).
    pub duration_secs: Option<f64>,
    /// Failure detail for [`TestOutcome::Failed`] /
    /// [`TestOutcome::Error`] results that carried any.
    pub failure: Option<TestFailure>,
}

impl TestResult {
    /// Display name joining class and test (`Day01Test > part1()`),
    /// matching the Gradle console spelling.
    pub fn display_name(&self) -> String {
        match &self.class_name {
            Some(class) if !class.is_empty() => format!("{class} > {}", self.name),
            _ => self.name.clone(),
        }
    }

    /// This result as a problems-panel [`Problem`], anchored at the
    /// failure's first user frame. `None` for passing/skipped tests
    /// and for failures with no recorded detail.
    pub fn problem(&self) -> Option<Problem> {
        if !self.outcome.is_failure() {
            return None;
        }
        let failure = self.failure.as_ref()?;
        let message = if failure.type_name.as_deref() == Some(failure.message.as_str()) {
            self.display_name()
        } else {
            format!("{}: {}", self.display_name(), failure.message)
        };
        let mut prob = match (failure.file.clone(), failure.line) {
            (Some(file), Some(line)) => Problem::located(
                Severity::Error,
                message,
                MatcherKind::Java,
                file,
                Some(line),
                None,
            ),
            _ => Problem::new(Severity::Error, message, MatcherKind::Java),
        };
        prob.code = failure.type_name.clone();
        if let Some(trace) = &failure.stack_trace {
            prob.context = trace.lines().take(16).map(str::to_string).collect();
        }
        Some(prob)
    }
}

/// One JUnit `<testsuite>`: a named group of results plus duration.
/// Counts are computed from [`results`](TestSuiteResult::results)
/// (the header `tests=`/`failures=` attributes are not trusted —
/// they can disagree with the cases actually present).
#[derive(Debug, Clone, PartialEq)]
pub struct TestSuiteResult {
    /// Suite `name` attribute (usually the test class FQCN).
    pub name: Option<String>,
    pub duration_secs: Option<f64>,
    pub results: Vec<TestResult>,
}

impl TestSuiteResult {
    pub fn total(&self) -> usize {
        self.results.len()
    }

    pub fn passed(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.outcome == TestOutcome::Passed)
            .count()
    }

    pub fn failed(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.outcome == TestOutcome::Failed)
            .count()
    }

    pub fn errors(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.outcome == TestOutcome::Error)
            .count()
    }

    pub fn skipped(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.outcome == TestOutcome::Skipped)
            .count()
    }

    /// Every failing result as a [`Problem`], in test order.
    pub fn problems(&self) -> Vec<Problem> {
        self.results
            .iter()
            .filter_map(TestResult::problem)
            .collect()
    }
}

/// A malformed JUnit XML report. Carries the byte offset where
/// parsing stopped so the shell can log a useful diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JUnitXmlError {
    pub offset: usize,
    pub message: String,
}

impl std::fmt::Display for JUnitXmlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "malformed JUnit XML at byte {}: {}",
            self.offset, self.message
        )
    }
}

impl std::error::Error for JUnitXmlError {}

fn xml_err(offset: usize, message: impl Into<String>) -> JUnitXmlError {
    JUnitXmlError {
        offset,
        message: message.into(),
    }
}

/// Cap on retained stack-trace text per failure. Bounds memory when
/// a hostile/broken runner floods a report; real traces are a few
/// KiB.
const MAX_STACK_CHARS: usize = 64 * 1024;
/// Cap on retained console stack/context lines per failure.
const MAX_CONSOLE_STACK_LINES: usize = 32;

// ---------------------------------------------------------------------------
// JUnit XML
// ---------------------------------------------------------------------------

/// Decodes the five predefined XML entities plus numeric character
/// references (`&#65;`, `&#x41;`). Unknown or malformed references
/// pass through verbatim.
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        let Some(semi) = tail.find(';') else {
            out.push('&');
            rest = tail;
            continue;
        };
        let entity = &tail[..semi];
        let decoded: Option<char> = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => {
                let parsed: Option<u32> = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    None
                };
                parsed.and_then(char::from_u32)
            }
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &tail[semi + 1..];
            }
            None => {
                // Leave the reference verbatim (e.g. `&nbsp;` in
                // system-out is irrelevant, and attribute values in
                // Gradle reports use only the predefined entities).
                out.push('&');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

enum Token {
    Open {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    Close(String),
    Text(String),
}

struct Scanner<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn err(&self, message: impl Into<String>) -> JUnitXmlError {
        xml_err(self.pos, message)
    }

    fn skip_until(&mut self, marker: &str) -> Result<(), JUnitXmlError> {
        match self.s[self.pos..].find(marker) {
            Some(at) => {
                self.pos += at + marker.len();
                Ok(())
            }
            None => Err(self.err(format!("unterminated, expected {marker:?}"))),
        }
    }

    fn skip_declaration(&mut self) -> Result<(), JUnitXmlError> {
        // `<!...>` (DOCTYPE and friends): scan to the closing `>`
        // honouring quotes and an internal `[ ... ]` subset.
        let bytes = self.s.as_bytes();
        let mut depth = 0i32;
        let mut quote: Option<u8> = None;
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            self.pos += 1;
            match quote {
                Some(q) => {
                    if b == q {
                        quote = None;
                    }
                }
                None => match b {
                    b'"' | b'\'' => quote = Some(b),
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    b'>' if depth <= 0 => return Ok(()),
                    _ => {}
                },
            }
        }
        Err(self.err("unterminated declaration"))
    }

    fn next_token(&mut self) -> Result<Option<Token>, JUnitXmlError> {
        loop {
            let rest = &self.s[self.pos..];
            if rest.is_empty() {
                return Ok(None);
            }
            if !rest.starts_with('<') {
                let end = rest.find('<').unwrap_or(rest.len());
                let text = decode_entities(&rest[..end]);
                self.pos += end;
                return Ok(Some(Token::Text(text)));
            }
            if rest.starts_with("<?") {
                self.pos += 2;
                self.skip_until("?>")?;
                continue;
            }
            if rest.starts_with("<!--") {
                self.pos += 4;
                self.skip_until("-->")?;
                continue;
            }
            if rest.starts_with("<![CDATA[") {
                let start = self.pos + "<![CDATA[".len();
                return match self.s[start..].find("]]>") {
                    Some(at) => {
                        let text = self.s[start..start + at].to_string();
                        self.pos = start + at + 3;
                        Ok(Some(Token::Text(text)))
                    }
                    None => Err(self.err("unterminated CDATA section")),
                };
            }
            if rest.starts_with("<!") {
                self.pos += 2;
                self.skip_declaration()?;
                continue;
            }
            if let Some(name) = rest.strip_prefix("</") {
                let Some(end) = name.find('>') else {
                    return Err(self.err("unterminated closing tag"));
                };
                self.pos += 2 + end + 1;
                return Ok(Some(Token::Close(name[..end].trim().to_string())));
            }
            // Opening tag.
            return self.open_tag().map(Some);
        }
    }

    fn open_tag(&mut self) -> Result<Token, JUnitXmlError> {
        // `self.s[self.pos] == '<'` and it is not a special form.
        let bytes = self.s.as_bytes();
        let mut i = self.pos + 1;
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        if i == name_start {
            return Err(self.err("empty tag name"));
        }
        let name = self.s[name_start..i].to_string();
        let mut attrs: Vec<(String, String)> = Vec::new();
        loop {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                self.pos = i;
                return Err(self.err("unterminated tag"));
            }
            if bytes[i] == b'>' {
                self.pos = i + 1;
                return Ok(Token::Open {
                    name,
                    attrs,
                    self_closing: false,
                });
            }
            if bytes[i] == b'/' {
                if bytes.get(i + 1) == Some(&b'>') {
                    self.pos = i + 2;
                    return Ok(Token::Open {
                        name,
                        attrs,
                        self_closing: true,
                    });
                }
                return Err(self.err("stray '/' in tag"));
            }
            // Attribute name.
            let attr_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'/'
                && bytes[i] != b'>'
            {
                i += 1;
            }
            if i == attr_start {
                self.pos = i;
                return Err(self.err("malformed attribute"));
            }
            let attr_name = self.s[attr_start..i].to_string();
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut value = String::new();
            if bytes.get(i) == Some(&b'=') {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let Some(&quote) = bytes.get(i) else {
                    self.pos = i;
                    return Err(self.err("unterminated attribute"));
                };
                if quote != b'"' && quote != b'\'' {
                    self.pos = i;
                    return Err(self.err("attribute value must be quoted"));
                }
                i += 1;
                let value_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    // Literal '<' and line breaks cannot appear in an
                    // attribute value (#672, fuzz-found): mutated
                    // reports otherwise swallow following markup into
                    // names, and the UI relies on single-line values.
                    // Escaped forms (&lt;, &#10;) go through entity
                    // decoding below (the &#10; case is rejected
                    // after decoding).
                    if bytes[i] == b'<' || bytes[i] == b'\n' || bytes[i] == b'\r' {
                        self.pos = i;
                        return Err(self.err("invalid character in attribute value"));
                    }
                    i += 1;
                }
                if i >= bytes.len() {
                    self.pos = i;
                    return Err(self.err("unterminated attribute value"));
                }
                value = decode_entities(&self.s[value_start..i]);
                if value.contains('\n') || value.contains('\r') {
                    self.pos = i;
                    return Err(self.err("invalid character in attribute value"));
                }
                i += 1;
            }
            attrs.push((attr_name, value));
        }
    }
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .rev()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn parse_duration(attrs: &[(String, String)], name: &str) -> Option<f64> {
    attr(attrs, name).and_then(|v| v.trim().parse::<f64>().ok())
}

/// In-flight `<failure>`/`<error>`/`<skipped>` capture.
struct FailureCapture {
    outcome: TestOutcome,
    message_attr: Option<String>,
    type_attr: Option<String>,
    text: String,
}

impl FailureCapture {
    fn finish(self) -> TestFailure {
        let trace = self.text.trim_end().to_string();
        let first_line = trace.lines().next().unwrap_or("").trim();
        // Type: explicit attribute, else the exception head of the
        // trace's first line. The first line doubles as the fallback
        // message when it is an exception line.
        let exc = parse_junit_exception(first_line);
        let type_name = self
            .type_attr
            .filter(|t| !t.is_empty())
            .or_else(|| exc.as_ref().map(|(class, _)| class.clone()));
        let first_exc_message = exc.map(|_| first_line.to_string());
        let message = self
            .message_attr
            .filter(|m| !m.is_empty())
            .or(first_exc_message)
            .filter(|m| !m.is_empty())
            .unwrap_or(match self.outcome {
                TestOutcome::Error => "test errored".to_string(),
                _ => "test failed".to_string(),
            });
        let (file, line) = first_user_frame(&trace);
        TestFailure {
            message,
            type_name,
            stack_trace: if trace.is_empty() { None } else { Some(trace) },
            file,
            line,
        }
    }
}

/// The `(file, line)` of the first stack frame that is not a
/// framework frame (JUnit/JDK/Gradle internals), in a JVM stack
/// trace's printed spelling. `None` when no user frame is present.
fn first_user_frame(stack: &str) -> (Option<String>, Option<u32>) {
    for raw in stack.lines() {
        let trimmed = raw.trim();
        if let Some((class, Some((file, ln)))) = parse_java_frame_full(trimmed) {
            if !is_framework_class(&class)
                && MatcherKind::from_extension(&file) == Some(MatcherKind::Java)
            {
                return (Some(file), Some(ln));
            }
        }
    }
    (None, None)
}

/// Parses a JUnit XML report (one `build/test-results` file) into
/// its suites. Accepts a bare `<testsuite>` root or a
/// `<testsuites>` wrapper (some runners nest suites there).
///
/// `system-out`/`system-err` bodies and unknown elements are
/// skipped (but must still be well-nested). Mismatched tags, a
/// `testcase` without a suite or `name`, and a document with no
/// suite are [`JUnitXmlError`]s.
///
/// # Examples
///
/// ```
/// use kestrel_tasks::test_results::parse_junit_xml;
///
/// let suites = parse_junit_xml(
///     "<testsuite name=\"s\"><testcase name=\"t\"/></testsuite>",
/// )
/// .unwrap();
/// assert_eq!(suites[0].results.len(), 1);
/// assert!(parse_junit_xml("<testsuite>").is_err());
/// ```
pub fn parse_junit_xml(xml: &str) -> Result<Vec<TestSuiteResult>, JUnitXmlError> {
    let mut scanner = Scanner { s: xml, pos: 0 };
    let mut suites: Vec<TestSuiteResult> = Vec::new();
    let mut suite: Option<TestSuiteResult> = None;
    let mut test: Option<TestResult> = None;
    let mut capture: Option<FailureCapture> = None;
    let mut stack: Vec<String> = Vec::new();

    while let Some(token) = scanner.next_token()? {
        match token {
            Token::Text(text) => {
                if let Some(cap) = capture.as_mut() {
                    // Append up to the cap on a char boundary.
                    let room = MAX_STACK_CHARS.saturating_sub(cap.text.len());
                    if room > 0 {
                        let mut end = text.len().min(room);
                        while end > 0 && !text.is_char_boundary(end) {
                            end -= 1;
                        }
                        cap.text.push_str(&text[..end]);
                    }
                }
            }
            Token::Close(name) => {
                match stack.last().map(String::as_str) {
                    Some(top) if top == name => {
                        stack.pop();
                    }
                    _ => {
                        return Err(xml_err(
                            scanner.pos,
                            format!("unexpected closing tag </{name}>"),
                        ));
                    }
                }
                match name.as_str() {
                    "failure" | "error" | "skipped" => {
                        let cap = capture.take().ok_or_else(|| {
                            xml_err(scanner.pos, format!("</{name}> without opener"))
                        })?;
                        let t = test.as_mut().ok_or_else(|| {
                            xml_err(scanner.pos, format!("</{name}> outside testcase"))
                        })?;
                        t.outcome = cap.outcome;
                        t.failure = Some(cap.finish());
                    }
                    "testcase" => {
                        let t = test
                            .take()
                            .ok_or_else(|| xml_err(scanner.pos, "</testcase> without opener"))?;
                        suite
                            .as_mut()
                            .ok_or_else(|| xml_err(scanner.pos, "</testcase> outside testsuite"))?
                            .results
                            .push(t);
                    }
                    "testsuite" => {
                        let s = suite
                            .take()
                            .ok_or_else(|| xml_err(scanner.pos, "</testsuite> without opener"))?;
                        suites.push(s);
                    }
                    _ => {}
                }
            }
            Token::Open {
                name,
                attrs,
                self_closing,
            } => {
                match name.as_str() {
                    "testsuite" => {
                        if suite.is_some() {
                            return Err(xml_err(scanner.pos, "nested <testsuite>"));
                        }
                        suite = Some(TestSuiteResult {
                            name: attr(&attrs, "name")
                                .filter(|v| !v.is_empty())
                                .map(str::to_string),
                            duration_secs: parse_duration(&attrs, "time"),
                            results: Vec::new(),
                        });
                        if self_closing {
                            suites.push(suite.take().unwrap());
                        } else {
                            stack.push(name);
                        }
                    }
                    "testcase" => {
                        if suite.is_none() {
                            return Err(xml_err(scanner.pos, "<testcase> outside <testsuite>"));
                        }
                        if test.is_some() {
                            return Err(xml_err(scanner.pos, "nested <testcase>"));
                        }
                        let test_name = attr(&attrs, "name").filter(|v| !v.is_empty());
                        let Some(test_name) = test_name else {
                            return Err(xml_err(scanner.pos, "<testcase> without name"));
                        };
                        let built = TestResult {
                            class_name: attr(&attrs, "classname")
                                .filter(|v| !v.is_empty())
                                .map(str::to_string),
                            name: test_name.to_string(),
                            outcome: TestOutcome::Passed,
                            duration_secs: parse_duration(&attrs, "time"),
                            failure: None,
                        };
                        if self_closing {
                            suite.as_mut().unwrap().results.push(built);
                        } else {
                            test = Some(built);
                            stack.push(name);
                        }
                    }
                    "failure" | "error" | "skipped" => {
                        if test.is_none() {
                            return Err(xml_err(
                                scanner.pos,
                                format!("<{name}> outside <testcase>"),
                            ));
                        }
                        if capture.is_some() {
                            return Err(xml_err(scanner.pos, "nested failure element"));
                        }
                        let outcome = match name.as_str() {
                            "error" => TestOutcome::Error,
                            "skipped" => TestOutcome::Skipped,
                            _ => TestOutcome::Failed,
                        };
                        let cap = FailureCapture {
                            outcome,
                            message_attr: attr(&attrs, "message").map(str::to_string),
                            type_attr: attr(&attrs, "type").map(str::to_string),
                            text: String::new(),
                        };
                        if self_closing {
                            let t = test.as_mut().unwrap();
                            t.outcome = cap.outcome;
                            t.failure = Some(cap.finish());
                        } else {
                            capture = Some(cap);
                            stack.push(name);
                        }
                    }
                    _ => {
                        // Unknown elements (testsuites, properties,
                        // system-out, …): keep nesting honest, ignore
                        // content.
                        if !self_closing {
                            stack.push(name);
                        }
                    }
                }
            }
        }
    }

    if !stack.is_empty() {
        return Err(xml_err(
            xml.len(),
            format!("unterminated <{}>", stack.last().unwrap()),
        ));
    }
    if suites.is_empty() {
        return Err(xml_err(0, "no <testsuite> found"));
    }
    Ok(suites)
}

// ---------------------------------------------------------------------------
// Gradle console test events
// ---------------------------------------------------------------------------

/// Parses one Gradle console test-event line body (no outcome):
/// returns `(display, outcome)` for `X > Y PASSED|FAILED|SKIPPED`.
fn parse_console_header(trimmed: &str) -> Option<(String, TestOutcome)> {
    for (suffix, outcome) in [
        (" PASSED", TestOutcome::Passed),
        (" FAILED", TestOutcome::Failed),
        (" SKIPPED", TestOutcome::Skipped),
    ] {
        if let Some(display) = trimmed.strip_suffix(suffix) {
            if display.contains(" > ") && !display.starts_with('>') {
                return Some((display.trim().to_string(), outcome));
            }
            return None;
        }
    }
    None
}

fn split_display(display: &str) -> (Option<String>, String) {
    match display.rsplit_once(" > ") {
        Some((class, name)) => (Some(class.trim().to_string()), name.trim().to_string()),
        None => (None, display.trim().to_string()),
    }
}

/// A `FAILED` console result still collecting its failure detail.
struct ConsoleFailure {
    result: TestResult,
    stack_lines: Vec<String>,
}

impl ConsoleFailure {
    fn finish(mut self) -> TestResult {
        let existing = self.result.failure.take();
        let trace = if self.stack_lines.is_empty() {
            None
        } else {
            Some(self.stack_lines.join("\n"))
        };
        let (file, line) = trace
            .as_deref()
            .map(first_user_frame)
            .unwrap_or((None, None));
        let type_name = existing
            .as_ref()
            .and_then(|f| f.type_name.clone())
            .or_else(|| {
                self.stack_lines
                    .iter()
                    .find_map(|l| parse_junit_exception(l.trim()))
                    .map(|(class, _)| class)
            });
        let message = existing
            .filter(|f| !f.message.is_empty())
            .map(|f| f.message)
            .unwrap_or_else(|| format!("{} failed", self.result.name));
        self.result.failure = Some(TestFailure {
            message,
            type_name,
            stack_trace: trace,
            file,
            line,
        });
        self.result
    }
}

/// Parses Gradle console test events into per-test results.
///
/// Recognises `Class > method() PASSED|FAILED|SKIPPED` lines (the
/// shapes `testLogging.events` produces; the default logging prints
/// the `FAILED` lines). ANSI colour is stripped. A `FAILED` result
/// is enriched from the detail lines Gradle prints under it — the
/// exception line and stack frames, indented — so its failure
/// carries the message/type and the first user frame's `file:line`.
/// All other output (task banners, `BUILD …`, summaries) is ignored.
///
/// # Examples
///
/// ```
/// use kestrel_tasks::test_results::{parse_gradle_console_tests, TestOutcome};
///
/// let out = "> Task :test\nDay01Test > part1() PASSED\nBUILD SUCCESSFUL in 1s\n";
/// let results = parse_gradle_console_tests(out);
/// assert_eq!(results.len(), 1);
/// assert_eq!(results[0].outcome, TestOutcome::Passed);
/// assert_eq!(results[0].class_name.as_deref(), Some("Day01Test"));
/// ```
pub fn parse_gradle_console_tests(text: &str) -> Vec<TestResult> {
    let mut results: Vec<TestResult> = Vec::new();
    let mut pending: Option<ConsoleFailure> = None;

    for raw in text.split('\n') {
        let stripped = strip_ansi(raw);
        let stripped = stripped.strip_suffix('\r').unwrap_or(&stripped);
        let line = match stripped.rfind('\r') {
            Some(at) => &stripped[at + 1..],
            None => stripped,
        };
        let trimmed = line.trim();

        if let Some((display, outcome)) = parse_console_header(trimmed) {
            if let Some(p) = pending.take() {
                results.push(p.finish());
            }
            let (class_name, name) = split_display(&display);
            let result = TestResult {
                class_name,
                name,
                outcome,
                duration_secs: None,
                failure: None,
            };
            if outcome == TestOutcome::Failed {
                pending = Some(ConsoleFailure {
                    result,
                    stack_lines: Vec::new(),
                });
            } else {
                results.push(result);
            }
            continue;
        }

        let Some(p) = pending.as_mut() else {
            continue;
        };
        if trimmed.is_empty()
            || trimmed.starts_with("> Task")
            || trimmed.starts_with("BUILD ")
            || is_junit_summary_line(trimmed)
        {
            results.push(pending.take().unwrap().finish());
            continue;
        }
        // Failure detail: the exception line sets message/type; the
        // first user frame anchors file:line (via finish()).
        if p.result.failure.is_none() {
            if let Some((class, message)) = parse_junit_exception(trimmed) {
                p.result.failure = Some(TestFailure {
                    message,
                    type_name: Some(class),
                    stack_trace: None,
                    file: None,
                    line: None,
                });
            }
        }
        if (line.starts_with(' ') || line.starts_with('\t'))
            && p.stack_lines.len() < MAX_CONSOLE_STACK_LINES
        {
            p.stack_lines.push(trimmed.to_string());
        }
    }
    if let Some(p) = pending.take() {
        results.push(p.finish());
    }
    results
}

/// All failing results in `results` as [`Problem`]s, in order.
pub fn test_results_to_problems(results: &[TestResult]) -> Vec<Problem> {
    results.iter().filter_map(TestResult::problem).collect()
}

/// All failing results across `suites` as [`Problem`]s, in order.
pub fn suites_to_problems(suites: &[TestSuiteResult]) -> Vec<Problem> {
    suites.iter().flat_map(TestSuiteResult::problems).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problems::parse_problems;

    const GRADLE_CONSOLE: &str = "\
> Task :test
Day01Test > part1() PASSED
Day01Test > part2() FAILED
    org.opentest4j.AssertionFailedError: expected: <42> but was: <41>
        at org.junit.jupiter.api.Assertions.fail(Assertions.java:112)
        at aoc.day01.Day01Test.part2(Day01Test.java:57)

Day01Test > part3() SKIPPED

3 tests completed, 1 failed, 1 skipped

> Task :test FAILED
BUILD FAILED in 2s
";

    const JUNIT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="aoc.day01.Day01Test" tests="3" skipped="1" failures="1" errors="0" time="0.42">
  <properties>
    <property name="java.version" value="21"/>
  </properties>
  <testcase name="part1()" classname="aoc.day01.Day01Test" time="0.01"/>
  <testcase name="part2()" classname="aoc.day01.Day01Test" time="0.02">
    <failure message="expected: &lt;42&gt; but was: &lt;41&gt;" type="org.opentest4j.AssertionFailedError">org.opentest4j.AssertionFailedError: expected: &lt;42&gt; but was: &lt;41&gt;
	at org.junit.jupiter.api.Assertions.fail(Assertions.java:112)
	at aoc.day01.Day01Test.part2(Day01Test.java:57)
</failure>
  </testcase>
  <testcase name="part3()" classname="aoc.day01.Day01Test" time="0.0">
    <skipped/>
  </testcase>
  <system-out><![CDATA[printing <raw> & stuff]]></system-out>
</testsuite>
"#;

    const JUNIT_XML_MULTI: &str = r#"<testsuites>
  <testsuite name="aoc.day01.Day01Test" tests="1" time="0.1">
    <testcase name="part1()" classname="aoc.day01.Day01Test" time="0.1"/>
  </testsuite>
  <testsuite name="aoc.day02.Day02Test" tests="1" failures="0" errors="1" time="0.2">
    <testcase name="part1()" classname="aoc.day02.Day02Test" time="0.2">
      <error message="boom" type="java.lang.NullPointerException">java.lang.NullPointerException: boom
	at aoc.day02.Day02Test.part1(Day02Test.java:9)
</error>
    </testcase>
  </testsuite>
</testsuites>
"#;

    #[test]
    fn attribute_value_with_literal_newline_or_angle_is_malformed() {
        // Fuzz-found (#672): a mutated testcase name quote swallowed
        // following markup (incl. literal newlines) into the name.
        // Attribute values must be single-line and contain no
        // literal '<'; escaped forms stay legal (covered by the
        // JUNIT_XML fixture's &lt;42&gt; message).
        for xml in [
            // Literal newline inside the quoted value.
            "<testsuite name=\"s\"><testcase name=\"a\nb\" time=\"0.1\"/></testsuite>",
            // Literal '<' (unescaped markup) inside the value.
            "<testsuite name=\"s\"><testcase name=\"a</testcase>\" time=\"0.1\"/></testsuite>",
            // Newline smuggled through a character reference.
            "<testsuite name=\"s\"><testcase name=\"a&#10;b\" time=\"0.1\"/></testsuite>",
            // Carriage return, raw and referenced.
            "<testsuite name=\"s\"><testcase name=\"a\rb\" time=\"0.1\"/></testsuite>",
            "<testsuite name=\"s\"><testcase name=\"a&#xD;b\" time=\"0.1\"/></testsuite>",
        ] {
            assert!(
                parse_junit_xml(xml).is_err(),
                "must reject as malformed: {xml:?}"
            );
        }
        // The fuzz artifact itself: mutated closing quote on the
        // first testcase, so the name ran to the next quote in the
        // document.
        let artifact = "<testsuite name=\"aoc.day01.Day01Test\" tests=\"2\" failures=\"1\" \
            time=\"0.3\">\n  <testcase name=\"para:57)\n</failure>\n  </testcase>\n\
            </test time=\"0.1\"/>\n</testsuite>";
        assert!(parse_junit_xml(artifact).is_err());
    }

    #[test]
    fn console_pass_fail_skip_with_failure_detail() {
        let results = parse_gradle_console_tests(GRADLE_CONSOLE);
        assert_eq!(results.len(), 3, "{results:?}");
        assert_eq!(results[0].outcome, TestOutcome::Passed);
        assert_eq!(results[0].display_name(), "Day01Test > part1()");
        assert!(results[0].failure.is_none());

        let failed = &results[1];
        assert_eq!(failed.outcome, TestOutcome::Failed);
        assert!(failed.outcome.is_failure());
        let failure = failed.failure.as_ref().expect("failure detail");
        assert_eq!(
            failure.type_name.as_deref(),
            Some("org.opentest4j.AssertionFailedError")
        );
        assert!(
            failure.message.contains("expected: <42> but was: <41>"),
            "{}",
            failure.message
        );
        assert_eq!(failure.file.as_deref(), Some("Day01Test.java"));
        assert_eq!(failure.line, Some(57));
        assert!(failure.stack_trace.is_some());

        assert_eq!(results[2].outcome, TestOutcome::Skipped);
        assert!(!results[2].outcome.is_failure());

        // The problems panel agrees with the problem matcher on the
        // same output: one anchored problem per failure.
        let problems = test_results_to_problems(&results);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].file.as_deref(), Some("Day01Test.java"));
        assert_eq!(problems[0].line, Some(57));
        assert_eq!(problems[0].kind, MatcherKind::Java);
        let matched = parse_problems(GRADLE_CONSOLE);
        assert_eq!(matched.len(), 1, "{matched:?}");
        assert_eq!(matched[0].line, Some(57));
    }

    #[test]
    fn console_nested_and_parameterised_names() {
        let text = "Day01Test > nested class > part1()[1] PASSED\nDay01Test > part1()[2] PASSED\n";
        let results = parse_gradle_console_tests(text);
        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(
            results[0].class_name.as_deref(),
            Some("Day01Test > nested class")
        );
        assert_eq!(results[0].name, "part1()[1]");
        assert_eq!(results[1].name, "part1()[2]");
    }

    #[test]
    fn console_failed_without_detail_still_records_failure() {
        let text = "Day01Test > part2() FAILED\n\nBUILD FAILED in 1s\n";
        let results = parse_gradle_console_tests(text);
        assert_eq!(results.len(), 1);
        let failure = results[0].failure.as_ref().expect("failure");
        assert_eq!(failure.file, None);
        assert_eq!(failure.line, None);
        // No file:line, but the failure must not vanish.
        let problems = test_results_to_problems(&results);
        assert_eq!(problems.len(), 1);
        assert!(!problems[0].has_location());
    }

    #[test]
    fn console_ansi_and_crlf_do_not_change_results() {
        let plain = "Day01Test > part1() PASSED\n";
        let fancy = "\u{1b}[32mDay01Test > part1() PASSED\u{1b}[0m\r\n";
        assert_eq!(
            parse_gradle_console_tests(fancy),
            parse_gradle_console_tests(plain)
        );
        // Task banners and summaries are not tests.
        assert!(parse_gradle_console_tests("> Task :test FAILED\nBUILD FAILED\n").is_empty());
        assert!(parse_gradle_console_tests("").is_empty());
    }

    #[test]
    fn junit_xml_single_suite_pass_fail_skip() {
        let suites = parse_junit_xml(JUNIT_XML).expect("fixture parses");
        assert_eq!(suites.len(), 1);
        let suite = &suites[0];
        assert_eq!(suite.name.as_deref(), Some("aoc.day01.Day01Test"));
        assert_eq!(suite.duration_secs, Some(0.42));
        assert_eq!(suite.total(), 3);
        assert_eq!(suite.passed(), 1);
        assert_eq!(suite.failed(), 1);
        assert_eq!(suite.errors(), 0);
        assert_eq!(suite.skipped(), 1);

        let failed = &suite.results[1];
        assert_eq!(failed.class_name.as_deref(), Some("aoc.day01.Day01Test"));
        assert_eq!(failed.name, "part2()");
        assert_eq!(failed.duration_secs, Some(0.02));
        let failure = failed.failure.as_ref().expect("failure");
        assert_eq!(failure.message, "expected: <42> but was: <41>");
        assert_eq!(
            failure.type_name.as_deref(),
            Some("org.opentest4j.AssertionFailedError")
        );
        assert_eq!(failure.file.as_deref(), Some("Day01Test.java"));
        assert_eq!(failure.line, Some(57));
        assert!(failure
            .stack_trace
            .as_deref()
            .is_some_and(|t| t.contains("Day01Test.part2")));

        let problems = suites_to_problems(&suites);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Error);
        assert_eq!(problems[0].line, Some(57));
        assert_eq!(
            problems[0].code.as_deref(),
            Some("org.opentest4j.AssertionFailedError")
        );
        assert!(
            problems[0].message.contains("expected: <42> but was: <41>"),
            "{}",
            problems[0].message
        );
    }

    #[test]
    fn junit_xml_wrapper_and_error_outcome() {
        let suites = parse_junit_xml(JUNIT_XML_MULTI).expect("fixture parses");
        assert_eq!(suites.len(), 2);
        assert_eq!(suites[0].passed(), 1);
        let err = &suites[1].results[0];
        assert_eq!(err.outcome, TestOutcome::Error);
        assert_eq!(suites[1].errors(), 1);
        let failure = err.failure.as_ref().expect("failure");
        assert_eq!(failure.message, "boom");
        assert_eq!(
            failure.type_name.as_deref(),
            Some("java.lang.NullPointerException")
        );
        assert_eq!(failure.file.as_deref(), Some("Day02Test.java"));
        assert_eq!(failure.line, Some(9));
    }

    #[test]
    fn junit_xml_failure_without_message_attr_uses_first_line() {
        let xml = "<testsuite name=\"s\"><testcase name=\"t()\" classname=\"C\">\
            <failure>java.lang.AssertionError: nope\n\tat C.t(C.java:3)</failure>\
            </testcase></testsuite>";
        let suites = parse_junit_xml(xml).unwrap();
        let f = suites[0].results[0].failure.as_ref().unwrap();
        assert_eq!(f.type_name.as_deref(), Some("java.lang.AssertionError"));
        assert!(f.message.contains("nope"), "{}", f.message);
        assert_eq!((f.file.as_deref(), f.line), (Some("C.java"), Some(3)));
    }

    #[test]
    fn junit_xml_entities_and_numeric_refs() {
        let xml = "<testsuite name=\"a &amp; b\"><testcase name=\"t &#65;&#x42;\"/></testsuite>";
        let suites = parse_junit_xml(xml).unwrap();
        assert_eq!(suites[0].name.as_deref(), Some("a & b"));
        assert_eq!(suites[0].results[0].name, "t AB");
    }

    #[test]
    fn junit_xml_malformed_inputs_error() {
        for bad in [
            "",
            "not xml at all",
            "<testsuite>",
            "<testsuite name=\"s\">",
            "<testsuite name=\"s\"></testsuites>",
            "<testsuite name=\"s\"><testcase/></testsuite>",
            "<testsuite name=\"s\"><testcase name=\"t\"></testsuite>",
            "<testcase name=\"t\"/>",
            "<testsuite name=\"s\"><testcase name=\"t\"><failure></testcase></testsuite>",
            "<testsuite name='s'><testcase name=\"t\"/></testsuite", // unterminated tag
        ] {
            assert!(parse_junit_xml(bad).is_err(), "should reject: {bad:?}");
        }
        // A valid empty suite is fine.
        let ok = parse_junit_xml("<testsuite name=\"s\" tests=\"0\"/>").unwrap();
        assert_eq!(ok[0].total(), 0);
    }

    #[test]
    fn outcome_spellings_and_display_name() {
        assert_eq!(TestOutcome::Passed.as_str(), "passed");
        assert_eq!(TestOutcome::Failed.as_str(), "failed");
        assert_eq!(TestOutcome::Error.as_str(), "error");
        assert_eq!(TestOutcome::Skipped.as_str(), "skipped");
        let bare = TestResult {
            class_name: None,
            name: "t()".into(),
            outcome: TestOutcome::Passed,
            duration_secs: None,
            failure: None,
        };
        assert_eq!(bare.display_name(), "t()");
        assert!(bare.problem().is_none());
    }

    mod prop {
        use super::*;
        use tear_pbt::prelude::*;

        /// Arbitrary text: XML parsing never panics, and any
        /// suite it accepts obeys the UI invariants.
        #[test]
        fn junit_xml_arbitrary_never_panics() {
            property(gens::string().max_len(4096), |_cx, xml: String| {
                if let Ok(suites) = parse_junit_xml(&xml) {
                    prop_assert!(!suites.is_empty());
                    for suite in &suites {
                        prop_assert_eq!(
                            suite.passed() + suite.failed() + suite.errors() + suite.skipped(),
                            suite.total()
                        );
                        for r in &suite.results {
                            prop_assert!(!r.name.is_empty(), "{r:?}");
                            if let Some(f) = &r.failure {
                                prop_assert!(!f.message.is_empty(), "{f:?}");
                                prop_assert!(f.line.is_none_or(|n| n > 0), "{f:?}");
                                if let Some(file) = &f.file {
                                    prop_assert!(!file.is_empty() && !file.contains('\n'), "{f:?}");
                                }
                                if r.outcome.is_failure() {
                                    prop_assert!(r.problem().is_some(), "{r:?}");
                                }
                            }
                        }
                    }
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Arbitrary text: console parsing never panics and
        /// every result is well-formed.
        #[test]
        fn console_arbitrary_never_panics() {
            property(gens::string().max_len(4096), |_cx, text: String| {
                for r in parse_gradle_console_tests(&text) {
                    prop_assert!(!r.name.is_empty(), "{r:?}");
                    if let Some(f) = &r.failure {
                        prop_assert!(!f.message.is_empty(), "{f:?}");
                        prop_assert!(f.line.is_none_or(|n| n > 0), "{f:?}");
                    }
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Entity decoding never panics and is a no-op without `&`.
        #[test]
        fn decode_entities_total() {
            property(gens::string().max_len(512), |_cx, text: String| {
                let once = decode_entities(&text);
                if !text.contains('&') {
                    prop_assert_eq!(&once, &text);
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
