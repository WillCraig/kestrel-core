//! Diagnostics store: `publishDiagnostics` and pull reports mapped to
//! buffer anchors that survive edits.
//!
//! A language server reports problems as LSP ranges — `(line,
//! character)` pairs counted in UTF-16 code units — against one
//! version of a document. The editor keeps editing after a report
//! arrives, so raw offsets would rot immediately. Instead,
//! [`DiagnosticsStore`] converts each range to char offsets in the
//! buffer the report was made against (via
//! [`Buffer::point_to_char`](kestrel_buffer::Buffer::point_to_char),
//! which clamps out-of-range positions and snaps mid-surrogate
//! columns down, exactly as the LSP position rules require) and
//! stores the endpoints as [`Anchor`]s that stick to the flagged
//! characters: the start with [`Bias::Right`] (just before the first
//! flagged char) and the end with [`Bias::Left`] (just after the last
//! flagged char). Text typed exactly at either boundary is therefore
//! *not* absorbed into the diagnostic — it stays outside the span
//! until the server republishes — while insertions inside the span
//! expand it and deletions inside shrink it. Queries resolve the
//! anchors against the live buffer, so diagnostics track the flagged
//! text through arbitrary later edits.
//!
//! Versioning: [`PublishDiagnosticsParams`] may carry the document
//! version the diagnostics were computed for. A publish whose version
//! is older than the stored one is stale and dropped wholesale — a
//! slow server must never resurrect squiggles for text that is gone.
//! Unversioned publishes always apply and leave version tracking
//! untouched. Pull reports (`textDocument/diagnostic` responses) have
//! no version of their own; callers pass the version they pulled for
//! and get the same stale protection, plus `resultId` bookkeeping for
//! `unchanged` short-circuits.
//!
//! Queries: [`DiagnosticsStore::document`] (all diagnostics, in
//! document order), [`DiagnosticsStore::in_range`] (overlap with a
//! char range — the viewport query), [`DiagnosticsStore::at_point`],
//! and [`DiagnosticsStore::next`] / [`DiagnosticsStore::previous`]
//! (strictly-after / strictly-before navigation by diagnostic start).
//! Severity counts ([`SeverityCounts`]) are kept per document and as
//! a project total; they do not need a buffer because severity never
//! changes when text moves.
//!
//! ```
//! use kestrel_buffer::{Bias, Buffer};
//! use kestrel_lsp::diagnostics::DiagnosticsStore;
//! use lsp_types::{Diagnostic, NumberOrString, Position, Range as LspRange};
//!
//! let mut buffer = Buffer::from_text("hello world\n");
//! let mut store = DiagnosticsStore::new();
//! let diag = Diagnostic {
//!     range: LspRange {
//!         start: Position { line: 0, character: 6 },
//!         end: Position { line: 0, character: 11 },
//!     },
//!     severity: Some(lsp_types::DiagnosticSeverity::WARNING),
//!     code: Some(NumberOrString::String("unused".into())),
//!     message: "unused variable".into(),
//!     ..Default::default()
//! };
//! store.publish("file:///ws/a.rs", Some(1), vec![diag], &buffer);
//!
//! // Typing before the diagnostic shifts it along.
//! buffer.insert(0, "say: ");
//! let resolved = store.document("file:///ws/a.rs", &buffer);
//! assert_eq!(resolved.len(), 1);
//! assert_eq!(&buffer.text()[resolved[0].range.clone()], "world");
//! let _ = Bias::Right; // start-anchor bias (see module docs)
//! ```

use std::collections::HashMap;
use std::fmt;

use kestrel_buffer::{Anchor, Bias, Buffer, Point};
use lsp_types::{
    Diagnostic, DiagnosticSeverity, DocumentDiagnosticReport, DocumentDiagnosticReportKind,
    PublishDiagnosticsParams,
};
use serde_json::Value;

/// Maximum diagnostics retained for one document from a single
/// publish/pull. A hostile or broken server cannot make the store
/// grow without bound; excess diagnostics are dropped (the tail of
/// the server's list) and the outcome counts only what was stored.
pub const MAX_DIAGNOSTICS_PER_DOCUMENT: usize = 10_000;

/// Method name of the push notification this store consumes.
pub const PUBLISH_DIAGNOSTICS_METHOD: &str = "textDocument/publishDiagnostics";

/// Diagnostic severity, finer than the wire enum: LSP severities are
/// 1–4, an omitted severity is the client's problem, and future
/// servers may send values we do not know.
///
/// [`Severity::from_lsp`] maps an omitted severity to
/// [`Severity::Error`] (the long-standing client convention: an
/// unlabelled problem is treated as an error) and unrecognised
/// numeric values to [`Severity::Information`], so they stay visible
/// without inflating the error count. Ordering is most-severe-first:
/// `Error < Warning < Information < Hint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// `DiagnosticSeverity::ERROR` (1), or an omitted severity.
    Error,
    /// `DiagnosticSeverity::WARNING` (2).
    Warning,
    /// `DiagnosticSeverity::INFORMATION` (3), or an unrecognised value.
    Information,
    /// `DiagnosticSeverity::HINT` (4).
    Hint,
}

impl Severity {
    /// Maps a wire severity (possibly absent) to the store's enum.
    pub fn from_lsp(severity: Option<DiagnosticSeverity>) -> Self {
        match severity {
            Some(severity) if severity == DiagnosticSeverity::ERROR => Severity::Error,
            Some(severity) if severity == DiagnosticSeverity::WARNING => Severity::Warning,
            Some(severity) if severity == DiagnosticSeverity::INFORMATION => Severity::Information,
            Some(severity) if severity == DiagnosticSeverity::HINT => Severity::Hint,
            Some(_) => Severity::Information,
            None => Severity::Error,
        }
    }

    /// The wire value for known severities (for round-tripping into
    /// LSP-shaped payloads).
    pub fn to_lsp(self) -> DiagnosticSeverity {
        match self {
            Severity::Error => DiagnosticSeverity::ERROR,
            Severity::Warning => DiagnosticSeverity::WARNING,
            Severity::Information => DiagnosticSeverity::INFORMATION,
            Severity::Hint => DiagnosticSeverity::HINT,
        }
    }
}

/// Per-file or per-project severity tallies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeverityCounts {
    /// Diagnostics counted as errors.
    pub errors: u32,
    /// Diagnostics counted as warnings.
    pub warnings: u32,
    /// Diagnostics counted as information.
    pub informations: u32,
    /// Diagnostics counted as hints.
    pub hints: u32,
}

impl SeverityCounts {
    /// Total diagnostics across severities.
    pub fn total(&self) -> u32 {
        self.errors
            .saturating_add(self.warnings)
            .saturating_add(self.informations)
            .saturating_add(self.hints)
    }

    /// Whether there are no diagnostics at all.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// Adds one diagnostic of `severity`.
    pub fn add(&mut self, severity: Severity) {
        match severity {
            Severity::Error => self.errors = self.errors.saturating_add(1),
            Severity::Warning => self.warnings = self.warnings.saturating_add(1),
            Severity::Information => self.informations = self.informations.saturating_add(1),
            Severity::Hint => self.hints = self.hints.saturating_add(1),
        }
    }

    /// Folds `other` into `self` (project totals from per-file counts).
    pub fn merge(&mut self, other: SeverityCounts) {
        self.errors = self.errors.saturating_add(other.errors);
        self.warnings = self.warnings.saturating_add(other.warnings);
        self.informations = self.informations.saturating_add(other.informations);
        self.hints = self.hints.saturating_add(other.hints);
    }
}

/// One stored diagnostic: the server's payload plus anchored
/// endpoints in the buffer it was published against.
#[derive(Debug, Clone)]
pub struct StoredDiagnostic {
    /// The diagnostic exactly as the server sent it (its `range` is
    /// the original UTF-16 LSP range).
    pub diagnostic: Diagnostic,
    /// Start anchor ([`Bias::Right`]: sticks to the first flagged char).
    pub start: Anchor,
    /// End anchor ([`Bias::Left`]: sticks to just after the last flagged char).
    pub end: Anchor,
}

impl StoredDiagnostic {
    /// Effective severity (see [`Severity::from_lsp`]).
    pub fn severity(&self) -> Severity {
        Severity::from_lsp(self.diagnostic.severity)
    }

    /// The diagnostic's current char range in `buffer`, resolved
    /// through every edit since publish. Always within the buffer
    /// and always `start <= end`.
    pub fn range_in(&self, buffer: &Buffer) -> std::ops::Range<usize> {
        let start = self.start.resolve(buffer);
        let end = self.end.resolve(buffer);
        start.min(end)..end.max(start)
    }

    /// The diagnostic's current `(line, col)` endpoints in `buffer`
    /// (`col` in UTF-16 code units, LSP-style).
    pub fn points_in(&self, buffer: &Buffer) -> (Point, Point) {
        let range = self.range_in(buffer);
        (
            buffer.char_to_point(range.start),
            buffer.char_to_point(range.end),
        )
    }
}

/// A stored diagnostic resolved against a live buffer: the payload
/// borrowed from the store plus current char offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDiagnostic<'a> {
    /// The server's diagnostic payload.
    pub diagnostic: &'a Diagnostic,
    /// Current char range in the buffer.
    pub range: std::ops::Range<usize>,
    /// Effective severity.
    pub severity: Severity,
}

/// Outcome of applying a publish or pull report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// The report replaced the document's diagnostics.
    Applied {
        /// Diagnostics stored after applying (post-truncation).
        count: usize,
    },
    /// A pull report said `unchanged`; existing diagnostics were kept.
    Unchanged {
        /// Diagnostics retained.
        count: usize,
    },
    /// The report's version is older than the stored version; nothing
    /// was changed.
    Stale {
        /// Version carried by the discarded report.
        published_version: i32,
        /// Version the store already holds for the document.
        current_version: i32,
    },
}

/// Why a notification could not be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticsError {
    /// The params were not a valid `PublishDiagnosticsParams`.
    InvalidParams(String),
}

impl fmt::Display for DiagnosticsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiagnosticsError::InvalidParams(m) => {
                write!(f, "invalid {PUBLISH_DIAGNOSTICS_METHOD} params: {m}")
            }
        }
    }
}

impl std::error::Error for DiagnosticsError {}

/// Per-document state: versioned diagnostics plus pull bookkeeping.
#[derive(Debug, Clone, Default)]
struct DocumentDiagnostics {
    /// Newest accepted publish/pull version, when versioned.
    version: Option<i32>,
    /// `resultId` from the last pull report, for `previousResultId`.
    result_id: Option<String>,
    /// Diagnostics sorted by publish-time start offset, then end.
    /// Anchor resolution is monotone in the offset (same-bias anchors
    /// keep their relative order), so this stays document order.
    diagnostics: Vec<StoredDiagnostic>,
}

impl DocumentDiagnostics {
    fn counts(&self) -> SeverityCounts {
        let mut counts = SeverityCounts::default();
        for diagnostic in &self.diagnostics {
            counts.add(diagnostic.severity());
        }
        counts
    }
}

/// The diagnostics store: per-document diagnostics keyed by URI,
/// mapped to buffer anchors. See the module docs for the versioning
/// and anchoring contract.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticsStore {
    documents: HashMap<String, DocumentDiagnostics>,
}

impl DiagnosticsStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of documents with stored state (including documents
    /// whose diagnostics were published as empty).
    pub fn document_count(&self) -> usize {
        self.documents.len()
    }

    /// Whether `uri` has any stored state.
    pub fn contains(&self, uri: &str) -> bool {
        self.documents.contains_key(uri)
    }

    /// URIs with stored state, sorted for deterministic UI lists.
    pub fn uris(&self) -> Vec<String> {
        let mut uris: Vec<String> = self.documents.keys().cloned().collect();
        uris.sort();
        uris
    }

    /// The stored publish version for `uri`, when the document is
    /// known and versioned.
    pub fn version_of(&self, uri: &str) -> Option<i32> {
        self.documents.get(uri).and_then(|d| d.version)
    }

    /// The pull `resultId` last reported for `uri`, if any — pass it
    /// back as `previousResultId` on the next pull.
    pub fn result_id_of(&self, uri: &str) -> Option<&str> {
        self.documents.get(uri).and_then(|d| d.result_id.as_deref())
    }

    /// Number of diagnostics currently stored for `uri` (0 when the
    /// document is unknown or clean).
    pub fn diagnostic_count(&self, uri: &str) -> usize {
        self.documents.get(uri).map_or(0, |d| d.diagnostics.len())
    }

    /// Severity counts for one document (all zeros when unknown).
    pub fn counts_for(&self, uri: &str) -> SeverityCounts {
        self.documents
            .get(uri)
            .map_or_else(SeverityCounts::default, DocumentDiagnostics::counts)
    }

    /// Severity counts over every stored document.
    pub fn project_counts(&self) -> SeverityCounts {
        let mut total = SeverityCounts::default();
        for document in self.documents.values() {
            total.merge(document.counts());
        }
        total
    }

    /// Drops all state for `uri` (call on `didClose`). Returns whether
    /// anything was stored.
    pub fn clear(&mut self, uri: &str) -> bool {
        self.documents.remove(uri).is_some()
    }

    /// Drops every document.
    pub fn clear_all(&mut self) {
        self.documents.clear();
    }

    /// Applies a `publishDiagnostics` payload for `uri` against
    /// `buffer` (the document text the ranges refer to).
    ///
    /// Stale-version handling: when `version` is `Some(v)` and the
    /// store already holds a newer version for `uri`, the publish is
    /// discarded ([`ApplyOutcome::Stale`]). An equal version
    /// republishes (replaces). `None` always applies and does not
    /// clear version tracking.
    pub fn publish(
        &mut self,
        uri: &str,
        version: Option<i32>,
        diagnostics: Vec<Diagnostic>,
        buffer: &Buffer,
    ) -> ApplyOutcome {
        if let Some(stale) = self.stale_check(uri, version) {
            return stale;
        }
        let stored = convert_diagnostics(diagnostics, buffer);
        let count = stored.len();
        let document = self.documents.entry(uri.to_string()).or_default();
        if version.is_some() {
            document.version = version;
        }
        document.diagnostics = stored;
        ApplyOutcome::Applied { count }
    }

    /// Applies a whole `PublishDiagnosticsParams` (the push-path
    /// entry point). The URI is taken from the params.
    pub fn apply_publish_params(
        &mut self,
        params: &PublishDiagnosticsParams,
        buffer: &Buffer,
    ) -> ApplyOutcome {
        self.publish(
            &params.uri.to_string(),
            params.version,
            params.diagnostics.clone(),
            buffer,
        )
    }

    /// Applies a `textDocument/publishDiagnostics` notification's
    /// `params` JSON value. This is the glue between
    /// [`crate::Notification`] and the store: hand it
    /// `notification.params` plus the live buffer for the URI named
    /// inside.
    pub fn apply_publish_notification(
        &mut self,
        params: &Value,
        buffer: &Buffer,
    ) -> Result<ApplyOutcome, DiagnosticsError> {
        let parsed: PublishDiagnosticsParams = serde_json::from_value(params.clone())
            .map_err(|e| DiagnosticsError::InvalidParams(e.to_string()))?;
        Ok(self.apply_publish_params(&parsed, buffer))
    }

    /// Applies a pull report (`textDocument/diagnostic` response
    /// kinds) for `uri`. `version` is the document version the pull
    /// was made for, when the caller tracks one; the stale rules of
    /// [`DiagnosticsStore::publish`] apply.
    ///
    /// A `Full` report replaces the diagnostics and remembers its
    /// `result_id`; an `Unchanged` report keeps the current
    /// diagnostics and updates the `result_id`.
    pub fn apply_pull_report(
        &mut self,
        uri: &str,
        report: &DocumentDiagnosticReportKind,
        version: Option<i32>,
        buffer: &Buffer,
    ) -> ApplyOutcome {
        if let Some(stale) = self.stale_check(uri, version) {
            return stale;
        }
        match report {
            DocumentDiagnosticReportKind::Full(full) => {
                let stored = convert_diagnostics(full.items.clone(), buffer);
                let count = stored.len();
                let document = self.documents.entry(uri.to_string()).or_default();
                if version.is_some() {
                    document.version = version;
                }
                document.result_id.clone_from(&full.result_id);
                document.diagnostics = stored;
                ApplyOutcome::Applied { count }
            }
            DocumentDiagnosticReportKind::Unchanged(unchanged) => {
                let document = self.documents.entry(uri.to_string()).or_default();
                if version.is_some() {
                    document.version = version;
                }
                document.result_id = Some(unchanged.result_id.clone());
                ApplyOutcome::Unchanged {
                    count: document.diagnostics.len(),
                }
            }
        }
    }

    /// Applies a full pull response, including `relatedDocuments`.
    /// `buffer_for` supplies the live buffer per URI (related
    /// documents are usually not open; reports for URIs it returns
    /// `None` for are skipped). Returns the outcome for the primary
    /// document `uri`. Related reports are applied unversioned:
    /// pull versions are per-document, and related reports carry no
    /// version of their own, so stamping them with the primary
    /// document's version would corrupt their staleness checks.
    pub fn apply_pull_response(
        &mut self,
        uri: &str,
        report: &DocumentDiagnosticReport,
        version: Option<i32>,
        buffer: &Buffer,
        buffer_for: &dyn Fn(&str) -> Option<Buffer>,
    ) -> ApplyOutcome {
        let (kind, related) = match report {
            DocumentDiagnosticReport::Full(full) => {
                let kind =
                    DocumentDiagnosticReportKind::Full(lsp_types::FullDocumentDiagnosticReport {
                        result_id: full.full_document_diagnostic_report.result_id.clone(),
                        items: full.full_document_diagnostic_report.items.clone(),
                    });
                (kind, full.related_documents.clone())
            }
            DocumentDiagnosticReport::Unchanged(unchanged) => {
                let kind = DocumentDiagnosticReportKind::Unchanged(
                    lsp_types::UnchangedDocumentDiagnosticReport {
                        result_id: unchanged
                            .unchanged_document_diagnostic_report
                            .result_id
                            .clone(),
                    },
                );
                (kind, unchanged.related_documents.clone())
            }
        };
        let outcome = self.apply_pull_report(uri, &kind, version, buffer);
        if let Some(related) = related {
            for (related_uri, related_kind) in &related {
                let key = related_uri.to_string();
                if key == uri {
                    continue;
                }
                if let Some(related_buffer) = buffer_for(&key) {
                    self.apply_pull_report(&key, related_kind, None, &related_buffer);
                }
            }
        }
        outcome
    }

    /// All diagnostics for `uri`, resolved against `buffer` and in
    /// document order. Empty when the document is unknown or clean.
    pub fn document(&self, uri: &str, buffer: &Buffer) -> Vec<ResolvedDiagnostic<'_>> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        document
            .diagnostics
            .iter()
            .map(|d| resolved(d, buffer))
            .collect()
    }

    /// The stored (anchored) diagnostics for `uri`, unresolved. This
    /// is the form to keep in editor state alongside the buffer;
    /// resolve on demand with [`StoredDiagnostic::range_in`].
    pub fn stored(&self, uri: &str) -> &[StoredDiagnostic] {
        self.documents
            .get(uri)
            .map_or(&[], |d| d.diagnostics.as_slice())
    }

    /// Diagnostics overlapping the char `range` in `buffer` — the
    /// viewport/gutter query. Overlap is the usual half-open
    /// intersection, with zero-width diagnostics (and a zero-width
    /// query) treated as points contained in the other range
    /// (inclusive), so an empty diagnostic at a range edge is not
    /// lost. See `ranges_overlap`.
    pub fn in_range(
        &self,
        uri: &str,
        buffer: &Buffer,
        range: std::ops::Range<usize>,
    ) -> Vec<ResolvedDiagnostic<'_>> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        document
            .diagnostics
            .iter()
            .map(|d| resolved(d, buffer))
            .filter(|r| ranges_overlap(r.range.start, r.range.end, range.start, range.end))
            .collect()
    }

    /// Diagnostics covering char offset `offset` in `buffer`:
    /// `start <= offset < end`, plus zero-width diagnostics exactly
    /// at `offset`.
    pub fn at_point(
        &self,
        uri: &str,
        buffer: &Buffer,
        offset: usize,
    ) -> Vec<ResolvedDiagnostic<'_>> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        document
            .diagnostics
            .iter()
            .map(|d| resolved(d, buffer))
            .filter(|r| {
                (r.range.start <= offset && offset < r.range.end)
                    || (r.range.start == r.range.end && r.range.start == offset)
            })
            .collect()
    }

    /// The next diagnostic whose start is strictly after `after`
    /// (char offset in `buffer`'s current coordinates), for
    /// "next problem" navigation. Place the caret at a diagnostic's
    /// start and this moves to the following one; use
    /// [`DiagnosticsStore::at_point`] to fetch the diagnostic under
    /// the caret itself. No wrap-around: `None` past the last
    /// diagnostic.
    pub fn next(&self, uri: &str, buffer: &Buffer, after: usize) -> Option<ResolvedDiagnostic<'_>> {
        let document = self.documents.get(uri)?;
        document
            .diagnostics
            .iter()
            .map(|d| resolved(d, buffer))
            .find(|r| r.range.start > after)
    }

    /// The previous diagnostic whose start is strictly before
    /// `before` — the mirror of [`DiagnosticsStore::next`].
    pub fn previous(
        &self,
        uri: &str,
        buffer: &Buffer,
        before: usize,
    ) -> Option<ResolvedDiagnostic<'_>> {
        let document = self.documents.get(uri)?;
        document
            .diagnostics
            .iter()
            .map(|d| resolved(d, buffer))
            .rev()
            .find(|r| r.range.start < before)
    }

    /// The stale verdict for an incoming version, if any.
    fn stale_check(&self, uri: &str, version: Option<i32>) -> Option<ApplyOutcome> {
        let incoming = version?;
        let current = self.documents.get(uri).and_then(|d| d.version)?;
        if incoming < current {
            Some(ApplyOutcome::Stale {
                published_version: incoming,
                current_version: current,
            })
        } else {
            None
        }
    }
}

/// Resolves one stored diagnostic against `buffer`.
fn resolved<'a>(stored: &'a StoredDiagnostic, buffer: &Buffer) -> ResolvedDiagnostic<'a> {
    ResolvedDiagnostic {
        diagnostic: &stored.diagnostic,
        range: stored.range_in(buffer),
        severity: stored.severity(),
    }
}

/// Converts LSP diagnostics (UTF-16 ranges) against `buffer` into
/// anchored stored diagnostics.
///
/// Conversion goes through [`Buffer::point_to_char`], so columns past
/// the line end clamp to the line end, lines past EOF clamp to the
/// last line, and a column inside a surrogate pair snaps down to its
/// char. An inverted server range (`end < start` after conversion)
/// is normalised by swapping. The result is sorted by start offset,
/// then end offset, then message, and truncated to
/// [`MAX_DIAGNOSTICS_PER_DOCUMENT`].
fn convert_diagnostics(diagnostics: Vec<Diagnostic>, buffer: &Buffer) -> Vec<StoredDiagnostic> {
    let mut stored: Vec<StoredDiagnostic> = diagnostics
        .into_iter()
        .take(MAX_DIAGNOSTICS_PER_DOCUMENT)
        .map(|diagnostic| {
            let start = buffer.point_to_char(lsp_position(&diagnostic.range.start));
            let end = buffer.point_to_char(lsp_position(&diagnostic.range.end));
            let (start, end) = if start <= end {
                (start, end)
            } else {
                (end, start)
            };
            StoredDiagnostic {
                diagnostic,
                start: buffer.anchor_at(start, Bias::Right),
                end: buffer.anchor_at(end, Bias::Left),
            }
        })
        .collect();
    stored.sort_by(|a, b| {
        (
            a.start.offset(),
            a.end.offset(),
            a.diagnostic.message.as_str(),
        )
            .cmp(&(
                b.start.offset(),
                b.end.offset(),
                b.diagnostic.message.as_str(),
            ))
    });
    stored
}

/// An LSP position as a buffer [`Point`] (both count the column in
/// UTF-16 code units; the line/column values are widened, then
/// clamped by the buffer conversion).
fn lsp_position(position: &lsp_types::Position) -> Point {
    Point::new(position.line as usize, position.character as usize)
}

/// Half-open range overlap with a point rule for zero-width ranges:
/// two non-empty ranges intersect in the usual way; a zero-width
/// range counts as contained when the point lies within the other
/// range inclusive of both ends; two zero-width ranges intersect
/// only at the same point.
fn ranges_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    let a_empty = a_start >= a_end;
    let b_empty = b_start >= b_end;
    if a_empty && b_empty {
        a_start == b_start
    } else if a_empty {
        b_start <= a_start && a_start <= b_end
    } else if b_empty {
        a_start <= b_start && b_start <= a_end
    } else {
        a_start < b_end && b_start < a_end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::{DiagnosticSeverity, NumberOrString, Position, Range as LspRange};

    fn diag(
        start_line: u32,
        start_col: u32,
        end_line: u32,
        end_col: u32,
        severity: Option<DiagnosticSeverity>,
        message: &str,
    ) -> Diagnostic {
        Diagnostic {
            range: LspRange {
                start: Position {
                    line: start_line,
                    character: start_col,
                },
                end: Position {
                    line: end_line,
                    character: end_col,
                },
            },
            severity,
            code: None,
            code_description: None,
            source: None,
            message: message.to_string(),
            related_information: None,
            tags: None,
            data: None,
        }
    }

    fn messages<'a>(resolved: &[ResolvedDiagnostic<'a>]) -> Vec<&'a str> {
        resolved
            .iter()
            .map(|r| r.diagnostic.message.as_str())
            .collect()
    }

    #[test]
    fn utf16_ranges_convert_to_char_offsets() {
        // "a😀b\ncd": chars a0 😀1 b2 \n3 c4 d5. The emoji is 2 UTF-16
        // units, so line0 cols: a=0, 😀=1..3, b=3.
        let buffer = Buffer::from_text("a😀b\ncd");
        let mut store = DiagnosticsStore::new();
        let outcome = store.publish(
            "file:///a.txt",
            Some(1),
            vec![
                diag(0, 1, 0, 3, Some(DiagnosticSeverity::ERROR), "emoji"),
                diag(1, 1, 1, 2, None, "second line"),
                // Mid-surrogate column (2) snaps down to the emoji char.
                diag(0, 2, 0, 2, None, "mid-surrogate"),
                // Past EOF clamps to the buffer end.
                diag(9, 99, 9, 100, None, "past-eof"),
                // Past line end clamps to the line end (the '\n' is char 3;
                // line 1 starts at char 4).
                diag(1, 99, 1, 100, None, "past-line"),
            ],
            &buffer,
        );
        assert_eq!(outcome, ApplyOutcome::Applied { count: 5 });
        let resolved = store.document("file:///a.txt", &buffer);
        // Document order by resolved start: emoji(1..2), mid(1..1),
        // second-line(5..6); past-line and past-eof both clamp to the
        // final char boundary... past-line clamps to end of line 1 = 6,
        // past-eof clamps to last line end = 6. Order among equal
        // starts is by end offset at publish time (then message).
        let by_message: std::collections::HashMap<&str, std::ops::Range<usize>> = resolved
            .iter()
            .map(|r| (r.diagnostic.message.as_str(), r.range.clone()))
            .collect();
        assert_eq!(by_message["emoji"], 1..2);
        assert_eq!(by_message["mid-surrogate"], 1..1);
        assert_eq!(by_message["second line"], 5..6);
        assert_eq!(by_message["past-eof"], 6..6);
        assert_eq!(by_message["past-line"], 6..6);
        assert_eq!(buffer.slice(by_message["emoji"].clone()), "😀");
    }

    #[test]
    fn crlf_lines_are_addressed_by_lsp_lines() {
        let buffer = Buffer::from_text("ab\r\ncd\re\nf");
        let mut store = DiagnosticsStore::new();
        store.publish(
            "file:///a.txt",
            None,
            vec![
                diag(1, 0, 1, 2, None, "cd"),
                diag(2, 1, 2, 1, None, "empty"),
            ],
            &buffer,
        );
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(resolved[0].range, 4..6);
        assert_eq!(&buffer.text()[resolved[0].range.clone()], "cd");
        assert_eq!(resolved[1].range, 8..8);
    }

    #[test]
    fn diagnostics_survive_edits_after_publish() {
        let mut buffer = Buffer::from_text("hello world, hello kestrel");
        let mut store = DiagnosticsStore::new();
        // Second "hello" at chars 13..18.
        store.publish(
            "file:///a.txt",
            Some(1),
            vec![diag(
                0,
                13,
                0,
                18,
                Some(DiagnosticSeverity::WARNING),
                "second",
            )],
            &buffer,
        );
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(&buffer.text()[resolved[0].range.clone()], "hello");

        // Insert before: shifts.
        buffer.insert(0, "say: ");
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(resolved[0].range, 18..23);
        assert_eq!(&buffer.text()[resolved[0].range.clone()], "hello");

        // Insert exactly at the start (Right bias): not absorbed —
        // the span sticks to the flagged "hello" behind the new text.
        buffer.insert(18, "big ");
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(resolved[0].range, 22..27);
        assert_eq!(&buffer.text()[resolved[0].range.clone()], "hello");

        // Insert exactly at the end (Left bias): not absorbed either.
        let end = resolved[0].range.end;
        buffer.insert(end, "!");
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(&buffer.text()[resolved[0].range.clone()], "hello");

        // Insert strictly inside: expands.
        let inside = resolved[0].range.start + 2;
        buffer.insert(inside, "??");
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(&buffer.text()[resolved[0].range.clone()], "he??llo");

        // Delete covering the whole diagnostic: collapses to the
        // deletion point, still a valid (empty) range.
        let range = resolved[0].range.clone();
        buffer.delete(range.clone());
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(resolved[0].range, range.start..range.start);
    }

    #[test]
    fn stale_versions_are_discarded() {
        let buffer = Buffer::from_text("abcd");
        let mut store = DiagnosticsStore::new();
        let uri = "file:///a.txt";

        let outcome = store.publish(uri, Some(5), vec![diag(0, 0, 0, 1, None, "v5")], &buffer);
        assert_eq!(outcome, ApplyOutcome::Applied { count: 1 });
        assert_eq!(store.version_of(uri), Some(5));

        // Older version: discarded wholesale, contents untouched.
        let outcome = store.publish(uri, Some(3), vec![diag(0, 1, 0, 2, None, "v3")], &buffer);
        assert_eq!(
            outcome,
            ApplyOutcome::Stale {
                published_version: 3,
                current_version: 5
            }
        );
        assert_eq!(messages(&store.document(uri, &buffer)), ["v5"]);

        // Same version republishes (replaces).
        let outcome = store.publish(uri, Some(5), vec![diag(0, 2, 0, 3, None, "v5b")], &buffer);
        assert_eq!(outcome, ApplyOutcome::Applied { count: 1 });
        assert_eq!(messages(&store.document(uri, &buffer)), ["v5b"]);

        // Newer version applies and advances tracking.
        let outcome = store.publish(uri, Some(6), vec![], &buffer);
        assert_eq!(outcome, ApplyOutcome::Applied { count: 0 });
        assert_eq!(store.version_of(uri), Some(6));
        assert!(store.document(uri, &buffer).is_empty());

        // Unversioned publish always applies, keeps version tracking…
        let outcome = store.publish(uri, None, vec![diag(0, 0, 0, 1, None, "unv")], &buffer);
        assert_eq!(outcome, ApplyOutcome::Applied { count: 1 });
        assert_eq!(store.version_of(uri), Some(6));
        // …so a still-older versioned publish remains stale afterwards.
        let outcome = store.publish(uri, Some(4), vec![diag(0, 0, 0, 1, None, "v4")], &buffer);
        assert!(matches!(outcome, ApplyOutcome::Stale { .. }));
        assert_eq!(messages(&store.document(uri, &buffer)), ["unv"]);

        // Unversioned-first stores accept any later version.
        let mut store = DiagnosticsStore::new();
        store.publish(uri, None, vec![diag(0, 0, 0, 1, None, "u")], &buffer);
        assert_eq!(store.version_of(uri), None);
        let outcome = store.publish(uri, Some(1), vec![diag(0, 0, 0, 1, None, "v1")], &buffer);
        assert_eq!(outcome, ApplyOutcome::Applied { count: 1 });
        assert_eq!(store.version_of(uri), Some(1));
    }

    #[test]
    fn severity_counts_per_file_and_project() {
        let buffer = Buffer::from_text("abcd\nabcd");
        let mut store = DiagnosticsStore::new();
        store.publish(
            "file:///a.rs",
            Some(1),
            vec![
                diag(0, 0, 0, 1, Some(DiagnosticSeverity::ERROR), "e1"),
                diag(0, 1, 0, 2, Some(DiagnosticSeverity::ERROR), "e2"),
                diag(0, 2, 0, 3, Some(DiagnosticSeverity::WARNING), "w1"),
                diag(0, 3, 0, 4, None, "unlabelled-is-error"),
                diag(1, 0, 1, 1, Some(DiagnosticSeverity::HINT), "h1"),
            ],
            &buffer,
        );
        store.publish(
            "file:///b.rs",
            Some(1),
            vec![diag(
                0,
                0,
                0,
                1,
                Some(DiagnosticSeverity::INFORMATION),
                "i1",
            )],
            &buffer,
        );
        let a = store.counts_for("file:///a.rs");
        assert_eq!(
            a,
            SeverityCounts {
                errors: 3,
                warnings: 1,
                informations: 0,
                hints: 1
            }
        );
        assert_eq!(a.total(), 5);
        let project = store.project_counts();
        assert_eq!(project.total(), 6);
        assert_eq!(project.informations, 1);
        assert_eq!(
            store.counts_for("file:///missing"),
            SeverityCounts::default()
        );
        // Clearing a document removes it from project totals.
        assert!(store.clear("file:///a.rs"));
        assert!(!store.clear("file:///a.rs"));
        assert_eq!(store.project_counts().total(), 1);
        store.clear_all();
        assert_eq!(store.project_counts(), SeverityCounts::default());
        assert_eq!(store.document_count(), 0);
    }

    #[test]
    fn unknown_severity_values_count_as_information() {
        let weird: DiagnosticSeverity = serde_json::from_value(serde_json::json!(9)).unwrap();
        assert_eq!(Severity::from_lsp(Some(weird)), Severity::Information);
        assert_eq!(Severity::from_lsp(None), Severity::Error);
        assert_eq!(
            Severity::from_lsp(Some(DiagnosticSeverity::ERROR)),
            Severity::Error
        );
        assert_eq!(
            Severity::from_lsp(Some(DiagnosticSeverity::HINT)),
            Severity::Hint
        );
        // Round-trip of the known values.
        for severity in [
            Severity::Error,
            Severity::Warning,
            Severity::Information,
            Severity::Hint,
        ] {
            assert_eq!(Severity::from_lsp(Some(severity.to_lsp())), severity);
        }
        // Ordering: most severe first.
        assert!(Severity::Error < Severity::Warning);
        assert!(Severity::Warning < Severity::Information);
        assert!(Severity::Information < Severity::Hint);
    }

    #[test]
    fn queries_in_range_at_point_next_previous() {
        let buffer = Buffer::from_text("The quick brown fox jumps");
        let mut store = DiagnosticsStore::new();
        let uri = "file:///a.txt";
        store.publish(
            uri,
            Some(1),
            vec![
                diag(0, 4, 0, 9, Some(DiagnosticSeverity::WARNING), "quick"),
                diag(0, 10, 0, 15, Some(DiagnosticSeverity::ERROR), "brown"),
                diag(0, 20, 0, 20, Some(DiagnosticSeverity::HINT), "point"),
            ],
            &buffer,
        );
        // in_range: overlap, boundary-touching excluded for non-empty.
        assert_eq!(
            messages(&store.in_range(uri, &buffer, 0..4)),
            [] as [&str; 0]
        );
        assert_eq!(messages(&store.in_range(uri, &buffer, 0..5)), ["quick"]);
        assert_eq!(
            messages(&store.in_range(uri, &buffer, 9..10)),
            [] as [&str; 0]
        );
        assert_eq!(
            messages(&store.in_range(uri, &buffer, 8..11)),
            ["quick", "brown"]
        );
        // Zero-width diagnostic is a point: found by a range covering
        // it, and by a zero-width query exactly on it.
        assert_eq!(messages(&store.in_range(uri, &buffer, 19..21)), ["point"]);
        assert_eq!(messages(&store.in_range(uri, &buffer, 20..20)), ["point"]);
        assert_eq!(
            messages(&store.in_range(uri, &buffer, 21..22)),
            [] as [&str; 0]
        );

        // at_point: inside counts, the end boundary does not (except
        // zero-width diagnostics).
        assert_eq!(messages(&store.at_point(uri, &buffer, 4)), ["quick"]);
        assert_eq!(messages(&store.at_point(uri, &buffer, 9)), [] as [&str; 0]);
        assert_eq!(messages(&store.at_point(uri, &buffer, 20)), ["point"]);

        // next/previous are strict on the diagnostic start.
        assert_eq!(
            store.next(uri, &buffer, 0).unwrap().diagnostic.message,
            "quick"
        );
        assert_eq!(
            store.next(uri, &buffer, 4).unwrap().diagnostic.message,
            "brown"
        );
        assert_eq!(
            store.next(uri, &buffer, 19).unwrap().diagnostic.message,
            "point"
        );
        assert!(store.next(uri, &buffer, 20).is_none());
        assert_eq!(
            store.previous(uri, &buffer, 20).unwrap().diagnostic.message,
            "brown"
        );
        assert_eq!(
            store.previous(uri, &buffer, 10).unwrap().diagnostic.message,
            "quick"
        );
        assert!(store.previous(uri, &buffer, 4).is_none());

        // Unknown document: empty everywhere.
        assert!(store.document("file:///nope", &buffer).is_empty());
        assert!(store.next("file:///nope", &buffer, 0).is_none());
        assert!(store.previous("file:///nope", &buffer, 100).is_none());
    }

    #[test]
    fn navigation_tracks_edits() {
        let mut buffer = Buffer::from_text("aa bb cc");
        let mut store = DiagnosticsStore::new();
        let uri = "file:///a.txt";
        store.publish(
            uri,
            Some(1),
            vec![diag(0, 3, 0, 5, None, "bb"), diag(0, 6, 0, 8, None, "cc")],
            &buffer,
        );
        buffer.insert(0, "xx ");
        assert_eq!(
            store.next(uri, &buffer, 0).unwrap().diagnostic.message,
            "bb"
        );
        let next = store.next(uri, &buffer, 6).unwrap();
        assert_eq!(next.diagnostic.message, "cc");
        assert_eq!(&buffer.text()[next.range.clone()], "cc");
        assert_eq!(
            store
                .previous(uri, &buffer, 100)
                .unwrap()
                .diagnostic
                .message,
            "cc"
        );
    }

    #[test]
    fn inverted_ranges_normalise_and_order_is_document_order() {
        let buffer = Buffer::from_text("abcdefgh");
        let mut store = DiagnosticsStore::new();
        store.publish(
            "file:///a.txt",
            None,
            vec![
                diag(0, 6, 0, 8, None, "last"),
                diag(0, 5, 0, 2, None, "inverted"), // end < start as sent
                diag(0, 0, 0, 1, None, "first"),
            ],
            &buffer,
        );
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(messages(&resolved), ["first", "inverted", "last"]);
        assert_eq!(resolved[1].range, 2..5);
    }

    #[test]
    fn publish_params_and_notification_glue() {
        let buffer = Buffer::from_text("abcd");
        let mut store = DiagnosticsStore::new();
        let params = serde_json::json!({
            "uri": "file:///a.txt",
            "version": 7,
            "diagnostics": [
                { "range": { "start": { "line": 0, "character": 1 },
                             "end": { "line": 0, "character": 3 } },
                  "severity": 2, "code": "W1", "source": "fake",
                  "message": "careful" }
            ]
        });
        let outcome = store.apply_publish_notification(&params, &buffer).unwrap();
        assert_eq!(outcome, ApplyOutcome::Applied { count: 1 });
        assert_eq!(store.version_of("file:///a.txt"), Some(7));
        let resolved = store.document("file:///a.txt", &buffer);
        assert_eq!(resolved[0].range, 1..3);
        assert_eq!(resolved[0].severity, Severity::Warning);
        assert_eq!(
            resolved[0].diagnostic.code,
            Some(NumberOrString::String("W1".to_string()))
        );

        // Malformed params are an error, never a panic, and the store
        // is untouched.
        let err = store
            .apply_publish_notification(&serde_json::json!({ "nope": 1 }), &buffer)
            .unwrap_err();
        assert!(matches!(err, DiagnosticsError::InvalidParams(_)));
        assert_eq!(store.diagnostic_count("file:///a.txt"), 1);

        // Typed params path agrees.
        let typed: PublishDiagnosticsParams = serde_json::from_value(params.clone()).unwrap();
        let mut other = DiagnosticsStore::new();
        assert_eq!(
            other.apply_publish_params(&typed, &buffer),
            ApplyOutcome::Applied { count: 1 }
        );
    }

    #[test]
    fn pull_full_unchanged_and_stale() {
        let buffer = Buffer::from_text("abcd");
        let mut store = DiagnosticsStore::new();
        let uri = "file:///a.txt";
        let full = DocumentDiagnosticReportKind::Full(lsp_types::FullDocumentDiagnosticReport {
            result_id: Some("r1".to_string()),
            items: vec![diag(0, 0, 0, 2, Some(DiagnosticSeverity::ERROR), "pulled")],
        });
        let outcome = store.apply_pull_report(uri, &full, Some(2), &buffer);
        assert_eq!(outcome, ApplyOutcome::Applied { count: 1 });
        assert_eq!(store.result_id_of(uri), Some("r1"));
        assert_eq!(store.version_of(uri), Some(2));

        // Unchanged keeps diagnostics, advances result_id.
        let unchanged =
            DocumentDiagnosticReportKind::Unchanged(lsp_types::UnchangedDocumentDiagnosticReport {
                result_id: "r2".to_string(),
            });
        let outcome = store.apply_pull_report(uri, &unchanged, Some(2), &buffer);
        assert_eq!(outcome, ApplyOutcome::Unchanged { count: 1 });
        assert_eq!(messages(&store.document(uri, &buffer)), ["pulled"]);
        assert_eq!(store.result_id_of(uri), Some("r2"));

        // A stale pull version is discarded even when unchanged.
        let outcome = store.apply_pull_report(uri, &unchanged, Some(1), &buffer);
        assert_eq!(
            outcome,
            ApplyOutcome::Stale {
                published_version: 1,
                current_version: 2
            }
        );
        assert_eq!(store.result_id_of(uri), Some("r2"));

        // Full with result_id None clears the remembered id.
        let full = DocumentDiagnosticReportKind::Full(lsp_types::FullDocumentDiagnosticReport {
            result_id: None,
            items: vec![],
        });
        assert_eq!(
            store.apply_pull_report(uri, &full, None, &buffer),
            ApplyOutcome::Applied { count: 0 }
        );
        assert_eq!(store.result_id_of(uri), None);
        assert_eq!(store.version_of(uri), Some(2)); // unversioned pull kept it
    }

    #[test]
    fn pull_response_applies_related_documents() {
        let main = Buffer::from_text("main");
        let other = Buffer::from_text("other text");
        let mut store = DiagnosticsStore::new();
        // Build the report from wire JSON, as a server would send it
        // (relatedDocuments is keyed by URI; the missing.txt entry has
        // no buffer available below and must be skipped).
        let report: DocumentDiagnosticReport = serde_json::from_value(serde_json::json!({
            "kind": "full",
            "resultId": "rm",
            "items": [
                { "range": { "start": { "line": 0, "character": 0 },
                             "end": { "line": 0, "character": 4 } },
                  "message": "in-main" }
            ],
            "relatedDocuments": {
                "file:///other.txt": {
                    "kind": "full", "resultId": "ro",
                    "items": [
                        { "range": { "start": { "line": 0, "character": 0 },
                                     "end": { "line": 0, "character": 5 } },
                          "message": "in-other" }
                    ]
                },
                "file:///missing.txt": {
                    "kind": "full",
                    "items": [
                        { "range": { "start": { "line": 0, "character": 0 },
                                     "end": { "line": 0, "character": 1 } },
                          "message": "in-missing" }
                    ]
                }
            }
        }))
        .unwrap();
        let buffer_for = |uri: &str| match uri {
            "file:///other.txt" => Some(other.clone()),
            _ => None,
        };
        let outcome =
            store.apply_pull_response("file:///main.txt", &report, Some(1), &main, &buffer_for);
        assert_eq!(outcome, ApplyOutcome::Applied { count: 1 });
        assert_eq!(
            messages(&store.document("file:///main.txt", &main)),
            ["in-main"]
        );
        assert_eq!(
            messages(&store.document("file:///other.txt", &other)),
            ["in-other"]
        );
        assert_eq!(store.result_id_of("file:///other.txt"), Some("ro"));
        assert!(!store.contains("file:///missing.txt"));
        assert_eq!(store.project_counts().total(), 2);
    }

    #[test]
    fn pull_response_related_documents_ignore_primary_version() {
        // Versions are per-document: a related report must neither
        // be dropped as stale by the primary's (lower) version nor
        // overwrite the related document's own stored version.
        let main = Buffer::from_text("main");
        let other = Buffer::from_text("other text");
        let mut store = DiagnosticsStore::new();
        let seeded = store.publish(
            "file:///other.txt",
            Some(10),
            vec![diag(0, 0, 0, 5, None, "old")],
            &other,
        );
        assert_eq!(seeded, ApplyOutcome::Applied { count: 1 });

        let report: DocumentDiagnosticReport = serde_json::from_value(serde_json::json!({
            "kind": "full",
            "items": [],
            "relatedDocuments": {
                "file:///other.txt": {
                    "kind": "full",
                    "items": [
                        { "range": { "start": { "line": 0, "character": 0 },
                                     "end": { "line": 0, "character": 5 } },
                          "message": "new" }
                    ]
                }
            }
        }))
        .unwrap();
        let buffer_for = |uri: &str| match uri {
            "file:///other.txt" => Some(other.clone()),
            _ => None,
        };
        store.apply_pull_response("file:///main.txt", &report, Some(5), &main, &buffer_for);
        assert_eq!(
            messages(&store.document("file:///other.txt", &other)),
            ["new"]
        );
        assert_eq!(store.version_of("file:///other.txt"), Some(10));
    }

    #[test]
    fn oversized_publishes_are_truncated() {
        let buffer = Buffer::from_text("abcd");
        let mut store = DiagnosticsStore::new();
        let many: Vec<Diagnostic> = (0..MAX_DIAGNOSTICS_PER_DOCUMENT + 5)
            .map(|_| diag(0, 0, 0, 1, None, "x"))
            .collect();
        let outcome = store.publish("file:///a.txt", None, many, &buffer);
        assert_eq!(
            outcome,
            ApplyOutcome::Applied {
                count: MAX_DIAGNOSTICS_PER_DOCUMENT
            }
        );
        assert_eq!(
            store.diagnostic_count("file:///a.txt"),
            MAX_DIAGNOSTICS_PER_DOCUMENT
        );
    }

    #[test]
    fn stored_anchors_resolve_directly() {
        let mut buffer = Buffer::from_text("hello world");
        let mut store = DiagnosticsStore::new();
        store.publish(
            "file:///a.txt",
            None,
            vec![diag(0, 6, 0, 11, None, "world")],
            &buffer,
        );
        let stored = store.stored("file:///a.txt");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].start.bias(), Bias::Right);
        assert_eq!(stored[0].end.bias(), Bias::Left);
        assert_eq!(
            stored[0].points_in(&buffer),
            (Point::new(0, 6), Point::new(0, 11))
        );
        buffer.insert(0, "say: ");
        assert_eq!(stored[0].range_in(&buffer), 11..16);
        assert_eq!(
            stored[0].points_in(&buffer),
            (Point::new(0, 11), Point::new(0, 16))
        );
        assert!(store.stored("file:///missing").is_empty());
    }

    #[test]
    fn uris_are_sorted() {
        let buffer = Buffer::from_text("x");
        let mut store = DiagnosticsStore::new();
        store.publish("file:///b", None, vec![], &buffer);
        store.publish("file:///a", None, vec![], &buffer);
        assert_eq!(store.uris(), ["file:///a", "file:///b"]);
    }

    mod proptests {
        use super::*;
        use tear_pbt::prelude::*;

        /// Overlap is symmetric, and a non-empty range always
        /// overlaps itself.
        #[test]
        fn overlap_is_symmetric_and_reflexive() {
            property(
                gens::tuple((
                    gens::usize_range(0..=49),
                    gens::usize_range(0..=49),
                    gens::usize_range(0..=49),
                    gens::usize_range(0..=49),
                )),
                |_cx, (a_start, a_len, b_start, b_len): (usize, usize, usize, usize)| {
                    let (a_end, b_end) = (a_start + a_len, b_start + b_len);
                    prop_assert_eq!(
                        ranges_overlap(a_start, a_end, b_start, b_end),
                        ranges_overlap(b_start, b_end, a_start, a_end)
                    );
                    if a_len > 0 {
                        prop_assert!(ranges_overlap(a_start, a_end, a_start, a_end));
                    }
                    if a_len == 0 {
                        prop_assert!(ranges_overlap(a_start, a_end, a_start, a_end));
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Any sequence of publishes leaves the store at the
        /// maximum version ever offered (or unversioned), holding
        /// the diagnostics of the last accepted publish. The
        /// oracle is a two-variable fold written directly from
        /// the versioning contract.
        #[test]
        fn stored_version_is_the_max_accepted() {
            property(
                gens::tuple((
                    gens::vec(gens::i32_range(0..=4), 0..12),
                    gens::vec(gens::bool(), 0..12),
                )),
                |_cx, (versions, unversioned): (Vec<i32>, Vec<bool>)| {
                    let buffer = Buffer::from_text("abcd");
                    let mut store = DiagnosticsStore::new();
                    let uri = "file:///a.txt";
                    let mut oracle_version: Option<i32> = None;
                    let mut oracle_message: Option<String> = None;
                    let steps = versions.len().max(unversioned.len());
                    for i in 0..steps {
                        let version = if unversioned.get(i).copied().unwrap_or(false) {
                            None
                        } else {
                            versions.get(i).copied()
                        };
                        let message = format!("step{i}");
                        let stale =
                            matches!((version, oracle_version), (Some(v), Some(cur)) if v < cur);
                        let outcome = store.publish(
                            uri,
                            version,
                            vec![diag(0, 0, 0, 1, None, &message)],
                            &buffer,
                        );
                        if stale {
                            let is_stale = matches!(outcome, ApplyOutcome::Stale { .. });
                            prop_assert!(is_stale);
                            prop_assert_eq!(store.diagnostic_count(uri), 1);
                        } else {
                            prop_assert_eq!(outcome, ApplyOutcome::Applied { count: 1 });
                            if version.is_some() {
                                oracle_version = version;
                            }
                            oracle_message = Some(message);
                        }
                        prop_assert_eq!(store.version_of(uri), oracle_version);
                        if let Some(expected) = &oracle_message {
                            let resolved = store.document(uri, &buffer);
                            prop_assert_eq!(resolved.len(), 1);
                            prop_assert_eq!(&resolved[0].diagnostic.message, expected);
                        }
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Severity counts always sum to the stored diagnostic
        /// count, per file and for the project.
        #[test]
        fn counts_sum_to_stored_total() {
            property(
                gens::vec(gens::u8_range(0..=5), 0..20),
                |_cx, severities: Vec<u8>| {
                    let buffer = Buffer::from_text("abcdefghijklmnopqrst");
                    let mut store = DiagnosticsStore::new();
                    let diagnostics: Vec<Diagnostic> = severities
                        .iter()
                        .enumerate()
                        .map(|(i, s)| {
                            let severity = match s {
                                0 => None,
                                1 => Some(DiagnosticSeverity::ERROR),
                                2 => Some(DiagnosticSeverity::WARNING),
                                3 => Some(DiagnosticSeverity::INFORMATION),
                                4 => Some(DiagnosticSeverity::HINT),
                                _ => serde_json::from_value(serde_json::json!(42)).ok(),
                            };
                            diag(0, i as u32, 0, (i + 1) as u32, severity, "m")
                        })
                        .collect();
                    let expected = diagnostics.len();
                    store.publish("file:///a.txt", None, diagnostics, &buffer);
                    prop_assert_eq!(store.diagnostic_count("file:///a.txt"), expected);
                    prop_assert_eq!(store.counts_for("file:///a.txt").total() as usize, expected);
                    prop_assert_eq!(store.project_counts().total() as usize, expected);
                    // Every diagnostic resolves inside the buffer.
                    for r in store.document("file:///a.txt", &buffer) {
                        prop_assert!(r.range.start <= r.range.end);
                        prop_assert!(r.range.end <= buffer.len_chars());
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Diagnostics published before a burst of random edits
        /// still resolve to valid, ordered ranges inside the
        /// edited buffer, and navigation queries never panic.
        #[test]
        fn diagnostics_survive_random_edits() {
            property(
                gens::tuple((
                    gens::vec(gens::u8_range(0..=3), 1..24),
                    gens::vec(
                        gens::tuple((
                            gens::usize_range(0..=23),
                            gens::usize_range(0..=3),
                            gens::bool(),
                        )),
                        0..16,
                    ),
                )),
                |_cx, (text, edits): (Vec<u8>, Vec<(usize, usize, bool)>)| {
                    let alphabet = ['a', 'b', 'c', 'd'];
                    let initial: String = text.iter().map(|&i| alphabet[i as usize]).collect();
                    let len = initial.chars().count();
                    let mut buffer = Buffer::from_text(&initial);
                    let mut store = DiagnosticsStore::new();
                    // One diagnostic over the middle of the initial text.
                    let mid = len / 2;
                    store.publish(
                        "file:///a.txt",
                        Some(1),
                        vec![diag(0, (mid / 2) as u32, 0, len as u32, None, "span")],
                        &buffer,
                    );
                    for &(at, delete_len, insert) in &edits {
                        let at = at.min(buffer.len_chars());
                        if insert {
                            buffer.insert(at, "xy");
                        } else {
                            let end = (at + delete_len).min(buffer.len_chars());
                            buffer.delete(at..end);
                        }
                        let resolved = store.document("file:///a.txt", &buffer);
                        prop_assert_eq!(resolved.len(), 1);
                        prop_assert!(resolved[0].range.start <= resolved[0].range.end);
                        prop_assert!(resolved[0].range.end <= buffer.len_chars());
                        // Queries stay total under every edit state.
                        let _ = store.in_range("file:///a.txt", &buffer, 0..buffer.len_chars());
                        let _ = store.next("file:///a.txt", &buffer, 0);
                        let _ = store.previous("file:///a.txt", &buffer, usize::MAX);
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
