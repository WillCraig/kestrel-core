//! The theme model: UI colors, scope rules, JSON loading, scope resolution
//! (`scope -> style`), and WCAG contrast auditing.
//!
//! # Theme JSON format (version 1)
//!
//! ```json
//! {
//!   "name": "My Theme",
//!   "formatVersion": 1,
//!   "appearance": "dark",
//!   "highContrast": false,
//!   "ui": {
//!     "background": "#282a36",
//!     "foreground": "#f8f8f2",
//!     "caret": "#f8f8f2",
//!     "selectionBackground": "#44475a",
//!     "selectionForeground": "#f8f8f2",
//!     "currentLineBackground": "#44475a",
//!     "lineNumberForeground": "#6272a4",
//!     "lineNumberActiveForeground": "#f8f8f2",
//!     "gutterBackground": "#282a36",
//!     "diffAdded": "#50fa7b",
//!     "diffModified": "#ffb86c",
//!     "diffDeleted": "#ff5555"
//!   },
//!   "scopes": [
//!     { "scope": "comment", "foreground": "#6272a4", "italic": true },
//!     { "scope": "keyword, storage", "foreground": "#ff79c6" },
//!     { "scope": "constant.numeric", "foreground": "#bd93f9" }
//!   ]
//! }
//! ```
//!
//! All `ui` fields are optional (missing fields fall back to the dark
//! defaults in [`UiColors::default`]); every scope-rule style field is
//! optional too. Unknown fields are ignored so newer files degrade
//! gracefully, but an unsupported `formatVersion` is an error.

use crate::color::{contrast_ratio, Rgba, MIN_CONTRAST_AA, MIN_NON_TEXT_CONTRAST};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The only theme JSON format version this build understands.
pub const SUPPORTED_FORMAT_VERSION: u32 = 1;
/// Theme files larger than this are rejected before parsing.
pub const MAX_THEME_BYTES: usize = 1024 * 1024;
/// Maximum number of scope rules after comma expansion.
pub const MAX_RULES: usize = 4096;
/// Maximum theme-name length in chars.
pub const MAX_NAME_LEN: usize = 128;
/// Maximum length of one scope selector in bytes.
pub const MAX_SCOPE_LEN: usize = 256;

fn default_theme_name() -> String {
    "Untitled Theme".to_string()
}

/// Whether a theme is meant for dark or light surroundings.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    /// Dark editor chrome/background.
    #[default]
    Dark,
    /// Light editor chrome/background.
    Light,
}

impl Appearance {
    /// The JSON spelling: `"dark"` or `"light"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    /// True for [`Appearance::Dark`].
    pub const fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }
}

fn night(hex: &str) -> Rgba {
    // Every literal below is a valid "#rrggbb" (asserted by tests).
    crate::color::parse_hex(hex).expect("built-in palette entry is valid hex")
}

/// Editor chrome colors. Every field is a text/UI color the shell needs to
/// paint a frame; syntax colors live in the scope rules instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UiColors {
    /// Editor background.
    pub background: Rgba,
    /// Default text color; also the fallback for scope styles without a color.
    pub foreground: Rgba,
    /// Text caret.
    pub caret: Rgba,
    /// Selection background.
    pub selection_background: Rgba,
    /// Selection foreground, if the theme wants one distinct from `foreground`.
    pub selection_foreground: Option<Rgba>,
    /// Background of the line containing the caret.
    pub current_line_background: Rgba,
    /// Inactive line-number color.
    pub line_number_foreground: Rgba,
    /// Current-line number color.
    pub line_number_active_foreground: Rgba,
    /// Gutter (line-number column) background.
    pub gutter_background: Rgba,
    /// Diff-gutter "added" marker.
    pub diff_added: Rgba,
    /// Diff-gutter "modified" marker.
    pub diff_modified: Rgba,
    /// Diff-gutter "deleted" marker.
    pub diff_deleted: Rgba,
}

impl Default for UiColors {
    /// Kestrel Night values, so a partial `ui` object still renders sensibly.
    fn default() -> Self {
        Self {
            background: night("#282a36"),
            foreground: night("#f8f8f2"),
            caret: night("#f8f8f2"),
            selection_background: night("#44475a"),
            selection_foreground: Some(night("#f8f8f2")),
            current_line_background: night("#44475a"),
            line_number_foreground: night("#6272a4"),
            line_number_active_foreground: night("#f8f8f2"),
            gutter_background: night("#282a36"),
            diff_added: night("#50fa7b"),
            diff_modified: night("#ffb86c"),
            diff_deleted: night("#ff5555"),
        }
    }
}

/// One scope rule: the style to apply to tokens whose scope matches `scope`.
///
/// `scope` may list several comma-separated selectors sharing this style.
/// Matching is by dot-segment prefix (see [`Theme::style_for`]); all style
/// fields are optional and cascade per-field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeRule {
    /// Dot-separated scope selector(s), e.g. `"keyword.control"` or
    /// `"entity.name.type, support.type"`. `"*"` matches every scope.
    pub scope: String,
    /// Token color, or `None` to inherit from a less specific rule / the
    /// editor foreground.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<Rgba>,
    /// Bold, when specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bold: Option<bool>,
    /// Italic, when specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
    /// Underline, when specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underline: Option<bool>,
}

impl ScopeRule {
    /// A rule that only sets a foreground color.
    pub fn colored(scope: impl Into<String>, foreground: Rgba) -> Self {
        Self {
            scope: scope.into(),
            foreground: Some(foreground),
            bold: None,
            italic: None,
            underline: None,
        }
    }
}

/// A fully resolved style for one scope: what the renderer actually paints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedStyle {
    /// Token color (never optional: falls back to the editor foreground).
    pub foreground: Rgba,
    /// Whether to synthesize/embolden the glyphs.
    pub bold: bool,
    /// Whether to synthesize/embolden the glyphs.
    pub italic: bool,
    /// Whether to underline the token.
    pub underline: bool,
}

impl ResolvedStyle {
    /// The style every scope gets when no rule matches.
    pub const fn plain(foreground: Rgba) -> Self {
        Self {
            foreground,
            bold: false,
            italic: false,
            underline: false,
        }
    }
}

/// One failing `(foreground, background)` pair from a contrast audit.
#[derive(Debug, Clone, PartialEq)]
pub struct ContrastViolation {
    /// What was being checked: a scope selector (`"comment"`), a scope on the
    /// current line (`"comment (current line)"`), or a UI slot
    /// (`"ui.foreground"`, `"ui.lineNumber"`, `"ui.selection"`, …).
    pub scope: String,
    /// The text color that was too close to its background.
    pub foreground: Rgba,
    /// The background it was measured against.
    pub background: Rgba,
    /// Measured WCAG contrast ratio.
    pub ratio: f64,
    /// Minimum ratio that was required.
    pub required: f64,
}

impl fmt::Display for ContrastViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{scope}: {fg} on {bg} is {ratio:.2}:1 (needs {required:.1}:1)",
            scope = self.scope,
            fg = self.foreground,
            bg = self.background,
            ratio = self.ratio,
            required = self.required,
        )
    }
}

/// Why a theme failed to load or validate. Parsing never panics: arbitrary
/// bytes produce `Err` here (the fuzz target in `fuzz/` proves it).
#[derive(Debug)]
pub enum ThemeError {
    /// The input was not valid theme JSON (bad syntax, bad hex color, wrong types).
    Json(serde_json::Error),
    /// The JSON root was not an object (themes are objects; serde's struct
    /// seq-form would otherwise accept `[…]`).
    NotAnObject,
    /// The input exceeded [`MAX_THEME_BYTES`].
    TooLarge {
        /// Actual size in bytes.
        size: usize,
        /// Maximum accepted size in bytes.
        max: usize,
    },
    /// `formatVersion` is not understood by this build.
    UnsupportedVersion(u32),
    /// The theme name is empty or all whitespace.
    EmptyName,
    /// The theme name exceeds [`MAX_NAME_LEN`].
    NameTooLong {
        /// Name length in chars.
        len: usize,
        /// Maximum accepted length.
        max: usize,
    },
    /// Too many scope rules (after comma expansion).
    TooManyRules {
        /// Rule count.
        count: usize,
        /// Maximum accepted count.
        max: usize,
    },
    /// A rule has an empty scope selector (or an empty comma-separated part).
    EmptyScope {
        /// Index of the offending rule.
        index: usize,
    },
    /// A scope selector exceeds [`MAX_SCOPE_LEN`].
    ScopeTooLong {
        /// Index of the offending rule.
        index: usize,
        /// Selector length in bytes.
        len: usize,
        /// Maximum accepted length.
        max: usize,
    },
}

impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(e) => write!(f, "invalid theme JSON: {e}"),
            Self::NotAnObject => write!(f, "theme JSON root must be an object"),
            Self::TooLarge { size, max } => {
                write!(f, "theme is {size} bytes, exceeding the {max}-byte limit")
            }
            Self::UnsupportedVersion(v) => write!(
                f,
                "unsupported theme formatVersion {v} (this build supports {SUPPORTED_FORMAT_VERSION})"
            ),
            Self::EmptyName => write!(f, "theme name is empty"),
            Self::NameTooLong { len, max } => {
                write!(f, "theme name is {len} chars, exceeding the {max}-char limit")
            }
            Self::TooManyRules { count, max } => {
                write!(f, "{count} scope rules exceeds the limit of {max}")
            }
            Self::EmptyScope { index } => write!(f, "scope rule {index} has an empty scope"),
            Self::ScopeTooLong { index, len, max } => write!(
                f,
                "scope rule {index} selector is {len} bytes, exceeding the {max}-byte limit"
            ),
        }
    }
}

impl std::error::Error for ThemeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(e) => Some(e),
            Self::NotAnObject
            | Self::TooLarge { .. }
            | Self::UnsupportedVersion(_)
            | Self::EmptyName
            | Self::NameTooLong { .. }
            | Self::TooManyRules { .. }
            | Self::EmptyScope { .. }
            | Self::ScopeTooLong { .. } => None,
        }
    }
}

impl From<serde_json::Error> for ThemeError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

/// A complete editor theme: metadata, UI colors, and scope rules.
///
/// # Examples
///
/// ```
/// use kestrel_theme::{Theme, parse_hex};
/// let theme = Theme::from_json_str(r##"{ "name": "T", "scopes": [
///     { "scope": "keyword", "foreground": "#ff79c6", "bold": true }
/// ]}"##).unwrap();
/// let style = theme.style_for("keyword.control");
/// assert_eq!(style.foreground, parse_hex("#ff79c6").unwrap());
/// assert!(style.bold);
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Theme {
    /// Display name, e.g. `"Kestrel Night"`.
    pub name: String,
    /// JSON format version; only [`SUPPORTED_FORMAT_VERSION`] is accepted
    /// when loading, but the field always round-trips.
    pub format_version: u32,
    /// Dark or light appearance.
    pub appearance: Appearance,
    /// Whether this theme was designed as a high-contrast variant.
    pub high_contrast: bool,
    /// Editor chrome colors.
    pub ui: UiColors,
    /// Scope rules, in file order. On equal specificity the later rule wins,
    /// so user rules appended after the built-ins override them.
    #[serde(rename = "scopes")]
    pub rules: Vec<ScopeRule>,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            name: default_theme_name(),
            format_version: SUPPORTED_FORMAT_VERSION,
            appearance: Appearance::Dark,
            high_contrast: false,
            ui: UiColors::default(),
            rules: Vec::new(),
        }
    }
}

/// Rejects non-object JSON roots before serde's struct deserializer can
/// accept its seq-form (`[name, version, …]`).
fn ensure_object_root(bytes: &[u8]) -> Result<(), ThemeError> {
    match bytes.iter().find(|b| !b.is_ascii_whitespace()) {
        Some(b'{') => Ok(()),
        _ => Err(ThemeError::NotAnObject),
    }
}

/// Specificity of `selector` against `query`: the segment count when the
/// selector matches (exact or dot-prefix, ASCII case-insensitive), else
/// `None`. `"*"` matches with specificity 0.
fn matching_specificity(selector: &str, query: &str) -> Option<usize> {
    let sel = selector.trim();
    if sel == "*" {
        return Some(0);
    }
    if sel.is_empty() || sel.len() > query.len() {
        return None;
    }
    let head = query.get(..sel.len())?;
    if !head.eq_ignore_ascii_case(sel) {
        return None;
    }
    if query.len() == sel.len() || query.as_bytes().get(sel.len()) == Some(&b'.') {
        Some(sel.matches('.').count() + 1)
    } else {
        None
    }
}

impl Theme {
    /// Parses a theme from JSON text, expanding comma-separated scope
    /// selectors and validating the result.
    ///
    /// Inputs larger than [`MAX_THEME_BYTES`] are rejected before parsing.
    pub fn from_json_str(input: &str) -> Result<Self, ThemeError> {
        if input.len() > MAX_THEME_BYTES {
            return Err(ThemeError::TooLarge {
                size: input.len(),
                max: MAX_THEME_BYTES,
            });
        }
        ensure_object_root(input.as_bytes())?;
        let mut theme: Self = serde_json::from_str(input)?;
        theme.normalize_and_validate()?;
        Ok(theme)
    }

    /// Parses a theme from JSON bytes. Invalid UTF-8 is a JSON error, not a panic.
    pub fn from_json_bytes(input: &[u8]) -> Result<Self, ThemeError> {
        if input.len() > MAX_THEME_BYTES {
            return Err(ThemeError::TooLarge {
                size: input.len(),
                max: MAX_THEME_BYTES,
            });
        }
        ensure_object_root(input)?;
        let mut theme: Self = serde_json::from_slice(input)?;
        theme.normalize_and_validate()?;
        Ok(theme)
    }

    /// Serializes to pretty JSON. Round-trips: `Theme::from_json_str(&t.to_json_string()?) == t`
    /// for any theme whose rules are already normalized (as produced by the loader).
    pub fn to_json_string(&self) -> Result<String, ThemeError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Expands comma-separated selectors into one rule per selector
    /// (trimmed, lowercased, order preserved), then validates.
    fn normalize_and_validate(&mut self) -> Result<(), ThemeError> {
        let mut expanded: Vec<ScopeRule> = Vec::with_capacity(self.rules.len());
        for rule in &self.rules {
            for part in rule.scope.split(',') {
                let selector = part.trim().to_ascii_lowercase();
                expanded.push(ScopeRule {
                    scope: selector,
                    foreground: rule.foreground,
                    bold: rule.bold,
                    italic: rule.italic,
                    underline: rule.underline,
                });
            }
        }
        self.rules = expanded;
        self.validate()
    }

    /// Checks the invariants the renderer relies on. The loader calls this
    /// automatically; call it after hand-building a `Theme`.
    pub fn validate(&self) -> Result<(), ThemeError> {
        if self.format_version != SUPPORTED_FORMAT_VERSION {
            return Err(ThemeError::UnsupportedVersion(self.format_version));
        }
        if self.name.trim().is_empty() {
            return Err(ThemeError::EmptyName);
        }
        let name_len = self.name.chars().count();
        if name_len > MAX_NAME_LEN {
            return Err(ThemeError::NameTooLong {
                len: name_len,
                max: MAX_NAME_LEN,
            });
        }
        if self.rules.len() > MAX_RULES {
            return Err(ThemeError::TooManyRules {
                count: self.rules.len(),
                max: MAX_RULES,
            });
        }
        for (index, rule) in self.rules.iter().enumerate() {
            // Validate comma-separated parts too, so hand-built themes that
            // skip loader normalization still fail loudly here.
            for part in rule.scope.split(',') {
                let selector = part.trim();
                if selector.is_empty() {
                    return Err(ThemeError::EmptyScope { index });
                }
                if selector.len() > MAX_SCOPE_LEN {
                    return Err(ThemeError::ScopeTooLong {
                        index,
                        len: selector.len(),
                        max: MAX_SCOPE_LEN,
                    });
                }
            }
        }
        Ok(())
    }

    /// Resolves the style for a syntax scope such as `"keyword.control"`,
    /// `"entity.name.function"` or `"constant.numeric"` (tree-sitter capture
    /// names and TextMate scopes both use dot-separated segments).
    ///
    /// Resolution is per field: for each of foreground/bold/italic/underline,
    /// the matching rule with the most dot-segments wins (`constant.numeric`
    /// beats `constant`), and ties go to the later rule. A selector matches
    /// a query when it is equal or a dot-boundary prefix (`keyword` matches
    /// `keyword.control`, but `key` does not match `keyword`); `"*"` matches
    /// everything at specificity 0. Matching is ASCII case-insensitive.
    /// Fields no rule specifies fall back to `ui.foreground` / `false`.
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_theme::Theme;
    /// let night = Theme::kestrel_night();
    /// assert!(night.style_for("comment.line.double-slash").italic);
    /// assert_eq!(
    ///     night.style_for("constant.numeric.integer").foreground,
    ///     night.style_for("constant.numeric").foreground,
    /// );
    /// ```
    pub fn style_for(&self, scope: &str) -> ResolvedStyle {
        // Single pass over the rules, tracking the winning
        // (specificity, index) per field. No allocation: matching is
        // ASCII case-insensitive in place.
        let query = scope.trim();
        let mut foreground: Option<(usize, usize, Rgba)> = None;
        let mut bold: Option<(usize, usize, bool)> = None;
        let mut italic: Option<(usize, usize, bool)> = None;
        let mut underline: Option<(usize, usize, bool)> = None;
        for (index, rule) in self.rules.iter().enumerate() {
            // A rule may carry several comma-separated selectors (manually
            // built themes are not normalized by the loader); best counts.
            let Some(spec) = rule
                .scope
                .split(',')
                .filter_map(|part| matching_specificity(part, query))
                .max()
            else {
                continue;
            };
            if let Some(value) = rule.foreground {
                if foreground.is_none_or(|(s, i, _)| (spec, index) >= (s, i)) {
                    foreground = Some((spec, index, value));
                }
            }
            if let Some(value) = rule.bold {
                if bold.is_none_or(|(s, i, _)| (spec, index) >= (s, i)) {
                    bold = Some((spec, index, value));
                }
            }
            if let Some(value) = rule.italic {
                if italic.is_none_or(|(s, i, _)| (spec, index) >= (s, i)) {
                    italic = Some((spec, index, value));
                }
            }
            if let Some(value) = rule.underline {
                if underline.is_none_or(|(s, i, _)| (spec, index) >= (s, i)) {
                    underline = Some((spec, index, value));
                }
            }
        }
        ResolvedStyle {
            foreground: foreground
                .map(|(_, _, value)| value)
                .unwrap_or(self.ui.foreground),
            bold: bold.map(|(_, _, value)| value).unwrap_or(false),
            italic: italic.map(|(_, _, value)| value).unwrap_or(false),
            underline: underline.map(|(_, _, value)| value).unwrap_or(false),
        }
    }

    /// Convenience: just the resolved foreground color for `scope`.
    pub fn foreground_for(&self, scope: &str) -> Rgba {
        self.style_for(scope).foreground
    }

    /// Audits every text color in the theme against the backgrounds it can
    /// be painted on, returning each pair below `min_ratio`.
    ///
    /// Checked pairs: editor foreground, line numbers (against both the
    /// gutter and the editor background), selection text, and every rule
    /// foreground — scope colors are checked against both `ui.background`
    /// and `ui.current_line_background` (labelled `"<scope> (current line)"`)
    /// because highlighted text can sit on either. The caret is a non-text
    /// indicator and is checked at [`MIN_NON_TEXT_CONTRAST`] instead.
    pub fn contrast_violations(&self, min_ratio: f64) -> Vec<ContrastViolation> {
        let mut violations = Vec::new();
        let check = |scope: &str,
                     foreground: Rgba,
                     background: Rgba,
                     required: f64,
                     violations: &mut Vec<ContrastViolation>| {
            let ratio = contrast_ratio(foreground, background);
            if ratio + 1e-9 < required {
                violations.push(ContrastViolation {
                    scope: scope.to_string(),
                    foreground,
                    background,
                    ratio,
                    required,
                });
            }
        };

        let ui = &self.ui;
        check(
            "ui.foreground",
            ui.foreground,
            ui.background,
            min_ratio,
            &mut violations,
        );
        check(
            "ui.foreground (current line)",
            ui.foreground,
            ui.current_line_background,
            min_ratio,
            &mut violations,
        );
        check(
            "ui.lineNumber",
            ui.line_number_foreground,
            ui.gutter_background,
            min_ratio,
            &mut violations,
        );
        check(
            "ui.lineNumber",
            ui.line_number_foreground,
            ui.background,
            min_ratio,
            &mut violations,
        );
        check(
            "ui.lineNumberActive",
            ui.line_number_active_foreground,
            ui.background,
            min_ratio,
            &mut violations,
        );
        check(
            "ui.selection",
            ui.selection_foreground.unwrap_or(ui.foreground),
            ui.selection_background,
            min_ratio,
            &mut violations,
        );
        check(
            "ui.caret",
            ui.caret,
            ui.background,
            MIN_NON_TEXT_CONTRAST,
            &mut violations,
        );

        for rule in &self.rules {
            let Some(foreground) = rule.foreground else {
                continue;
            };
            let scope = rule.scope.trim();
            if scope.is_empty() {
                continue;
            }
            check(scope, foreground, ui.background, min_ratio, &mut violations);
            check(
                &format!("{scope} (current line)"),
                foreground,
                ui.current_line_background,
                min_ratio,
                &mut violations,
            );
        }
        violations
    }

    /// True when [`Theme::contrast_violations`] finds nothing at `min_ratio`.
    pub fn meets_contrast(&self, min_ratio: f64) -> bool {
        self.contrast_violations(min_ratio).is_empty()
    }

    /// True when every text color meets WCAG AA ([`MIN_CONTRAST_AA`], 4.5:1).
    /// Kestrel Night High Contrast guarantees this; plain Kestrel Night does
    /// not (its comment color is intentionally dim).
    pub fn meets_wcag_aa(&self) -> bool {
        self.meets_contrast(MIN_CONTRAST_AA)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::parse_hex;
    use proptest::prelude::*;

    fn hex(s: &str) -> Rgba {
        parse_hex(s).unwrap()
    }

    #[test]
    fn partial_json_falls_back_to_dark_defaults() {
        let empty = Theme::from_json_str("{}").unwrap();
        assert_eq!(empty.name, "Untitled Theme");
        assert_eq!(empty.appearance, Appearance::Dark);
        assert_eq!(empty.ui.background, hex("#282a36"));
        assert!(empty.rules.is_empty());
        assert_eq!(empty.style_for("keyword").foreground, hex("#f8f8f2"));

        let partial =
            Theme::from_json_str(r##"{ "name": "X", "ui": { "background": "#000000" } }"##)
                .unwrap();
        assert_eq!(partial.ui.background, hex("#000000"));
        assert_eq!(
            partial.ui.foreground,
            hex("#f8f8f2"),
            "sibling fields default"
        );
    }

    #[test]
    fn loader_rejects_bad_inputs_without_panicking() {
        for bad in [
            "",
            "not json",
            "{",
            "[]",
            "42",
            r##"{ "ui": { "background": "red" } }"##,
            r##"{ "ui": { "background": "#12345" } }"##,
            r##"{ "ui": { "background": 42 } }"##,
            r##"{ "scopes": [{ "foreground": "#ff0000" }] }"##, // missing scope
            r##"{ "scopes": [{ "scope": "" }] }"##,
            r##"{ "scopes": [{ "scope": "  " }] }"##,
            r##"{ "scopes": [{ "scope": "keyword,,storage" }] }"##,
            r##"{ "name": "" }"##,
            r##"{ "name": "   " }"##,
            r##"{ "formatVersion": 2 }"##,
            r##"{ "formatVersion": 0 }"##,
            r##"{ "appearance": "sepia" }"##,
        ] {
            assert!(Theme::from_json_str(bad).is_err(), "{bad:?}");
        }
        assert!(matches!(
            Theme::from_json_str(r##"{ "formatVersion": 99 }"##),
            Err(ThemeError::UnsupportedVersion(99))
        ));
        assert!(matches!(
            Theme::from_json_bytes(&[0xff, 0xfe, 0x00, 0x7b]),
            Err(ThemeError::NotAnObject)
        ));
        assert!(matches!(
            Theme::from_json_bytes(b"{\xff}"),
            Err(ThemeError::Json(_))
        ));
    }

    #[test]
    fn loader_enforces_size_and_count_limits() {
        let huge = format!("{{ \"name\": \"{}\" }}", "a".repeat(200));
        assert!(matches!(
            Theme::from_json_str(&huge),
            Err(ThemeError::NameTooLong { .. })
        ));

        let oversized = " ".repeat(MAX_THEME_BYTES + 1);
        assert!(matches!(
            Theme::from_json_str(&oversized),
            Err(ThemeError::TooLarge { .. })
        ));
        assert!(matches!(
            Theme::from_json_bytes(oversized.as_bytes()),
            Err(ThemeError::TooLarge { .. })
        ));

        let mut long_scope = String::from(r##"{ "name": "X", "scopes": [{ "scope": ""##);
        long_scope.push_str(&"a".repeat(MAX_SCOPE_LEN + 1));
        long_scope.push_str(r##"" }] }"##);
        assert!(matches!(
            Theme::from_json_str(&long_scope),
            Err(ThemeError::ScopeTooLong { .. })
        ));

        let many_rules = format!(
            r##"{{ "name": "X", "scopes": [{}] }}"##,
            vec![r##"{ "scope": "keyword" }"##; MAX_RULES + 1].join(",")
        );
        assert!(matches!(
            Theme::from_json_str(&many_rules),
            Err(ThemeError::TooManyRules { .. })
        ));
    }

    #[test]
    fn comma_scopes_expand_and_normalize_case() {
        let theme = Theme::from_json_str(
            r##"{ "name": "X", "scopes": [
                { "scope": " Keyword , STORAGE.type ", "foreground": "#ff79c6" }
            ]}"##,
        )
        .unwrap();
        assert_eq!(theme.rules.len(), 2);
        assert_eq!(theme.rules[0].scope, "keyword");
        assert_eq!(theme.rules[1].scope, "storage.type");
        assert_eq!(theme.foreground_for("KEYWORD.CONTROL"), hex("#ff79c6"));
    }

    #[test]
    fn specificity_beats_order_and_later_rule_wins_ties() {
        let theme = Theme::from_json_str(
            r##"{ "name": "X", "scopes": [
                { "scope": "constant.numeric", "foreground": "#bd93f9" },
                { "scope": "constant", "foreground": "#ffb86c" },
                { "scope": "constant", "foreground": "#ff5555" }
            ]}"##,
        )
        .unwrap();
        // Most specific wins even though the generic rules come later.
        assert_eq!(theme.foreground_for("constant.numeric"), hex("#bd93f9"));
        assert_eq!(
            theme.foreground_for("constant.numeric.float"),
            hex("#bd93f9")
        );
        // Equal specificity: later rule wins.
        assert_eq!(theme.foreground_for("constant.language"), hex("#ff5555"));
    }

    #[test]
    fn prefix_matching_respects_dot_boundaries() {
        let theme = Theme::from_json_str(
            r##"{ "name": "X", "scopes": [
                { "scope": "key", "foreground": "#111111" },
                { "scope": "keyword", "foreground": "#222222" }
            ]}"##,
        )
        .unwrap();
        assert_eq!(theme.foreground_for("keyword"), hex("#222222"));
        assert_eq!(theme.foreground_for("keyword.control"), hex("#222222"));
        assert_eq!(theme.foreground_for("key"), hex("#111111"));
        assert_eq!(theme.foreground_for("keyboard"), theme.ui.foreground);
    }

    #[test]
    fn style_fields_cascade_independently() {
        let theme = Theme::from_json_str(
            r##"{ "name": "X", "scopes": [
                { "scope": "keyword", "foreground": "#ff79c6", "bold": true },
                { "scope": "keyword.control", "italic": true }
            ]}"##,
        )
        .unwrap();
        let control = theme.style_for("keyword.control.rust");
        assert_eq!(
            control.foreground,
            hex("#ff79c6"),
            "color from generic rule"
        );
        assert!(control.bold, "bold from generic rule");
        assert!(control.italic, "italic from specific rule");
        assert!(!control.underline);

        let plain_keyword = theme.style_for("keyword.operator");
        assert!(plain_keyword.bold);
        assert!(
            !plain_keyword.italic,
            "specific rule must not leak sideways"
        );
    }

    #[test]
    fn wildcard_matches_everything_at_lowest_specificity() {
        let theme = Theme::from_json_str(
            r##"{ "name": "X", "scopes": [
                { "scope": "*", "foreground": "#101010", "underline": true },
                { "scope": "string", "foreground": "#f1fa8c" }
            ]}"##,
        )
        .unwrap();
        let other = theme.style_for("comment");
        assert_eq!(other.foreground, hex("#101010"));
        assert!(other.underline);
        let string = theme.style_for("string.quoted");
        assert_eq!(string.foreground, hex("#f1fa8c"), "specific beats wildcard");
        assert!(string.underline, "unspecified fields still cascade from *");
    }

    #[test]
    fn unknown_and_empty_scopes_get_the_plain_default() {
        let theme = Theme::kestrel_night();
        for scope in ["", "  ", "totally.unknown.scope", ".", "..x"] {
            let style = theme.style_for(scope);
            assert_eq!(style.foreground, theme.ui.foreground, "{scope:?}");
            assert!(
                !style.bold && !style.italic && !style.underline,
                "{scope:?}"
            );
        }
    }

    #[test]
    fn hand_built_themes_resolve_without_loader_normalization() {
        // Comma selectors and mixed case in a hand-built Theme must work too.
        let theme = Theme {
            rules: vec![ScopeRule::colored("Keyword, Storage", hex("#ff79c6"))],
            ..Theme::default()
        };
        assert_eq!(theme.foreground_for("storage.type"), hex("#ff79c6"));
        assert_eq!(theme.foreground_for("KEYWORD"), hex("#ff79c6"));
    }

    #[test]
    fn json_round_trip_preserves_the_theme() {
        for theme in [
            Theme::kestrel_night(),
            Theme::kestrel_night_high_contrast(),
            Theme::kestrel_day(),
        ] {
            let json = theme.to_json_string().unwrap();
            let reparsed = Theme::from_json_str(&json).unwrap();
            assert_eq!(reparsed, theme, "round trip changed {}", theme.name);
        }
    }

    #[test]
    fn contrast_audit_flags_bad_pairs_with_details() {
        let theme = Theme::from_json_str(
            r##"{ "name": "Low",
                "ui": { "background": "#282a36", "foreground": "#3a3f52",
                        "lineNumberForeground": "#f8f8f2",
                        "lineNumberActiveForeground": "#f8f8f2",
                        "caret": "#f8f8f2",
                        "currentLineBackground": "#282a36",
                        "gutterBackground": "#282a36",
                        "selectionBackground": "#44475a" },
                "scopes": [{ "scope": "comment", "foreground": "#3a3f52" }] }"##,
        )
        .unwrap();
        let violations = theme.contrast_violations(MIN_CONTRAST_AA);
        assert!(!theme.meets_wcag_aa());
        assert!(
            violations.iter().any(|v| v.scope == "ui.foreground"),
            "{violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.scope == "comment"),
            "{violations:?}"
        );
        for v in &violations {
            assert!(v.ratio < v.required, "{v}");
            assert!(v.to_string().contains(v.scope.as_str()), "{v}");
        }
    }

    #[test]
    fn appearance_spellings_are_stable() {
        assert_eq!(Appearance::Dark.as_str(), "dark");
        assert_eq!(Appearance::Light.as_str(), "light");
        assert!(Appearance::Dark.is_dark());
        assert!(!Appearance::Light.is_dark());
        let light: Appearance = serde_json::from_str("\"light\"").unwrap();
        assert_eq!(light, Appearance::Light);
    }

    #[test]
    fn errors_have_useful_messages_and_sources() {
        let err = Theme::from_json_str("{").unwrap_err();
        assert!(err.to_string().contains("invalid theme JSON"), "{err}");
        assert!(std::error::Error::source(&err).is_some());

        let err = Theme::from_json_str(r##"{ "formatVersion": 7 }"##).unwrap_err();
        assert!(err.to_string().contains('7'), "{err}");
        assert!(std::error::Error::source(&err).is_none());

        let err = ThemeError::TooLarge { size: 5, max: 4 };
        assert!(err.to_string().contains('5'), "{err}");
    }

    proptest! {
        // The loader must be total: arbitrary text/bytes yield Ok or Err,
        // never a panic (this is the same property the fuzz target hammers).
        #[test]
        fn loader_and_resolver_never_panic_on_arbitrary_text(s: String) {
            if let Ok(theme) = Theme::from_json_str(&s) {
                let _ = theme.style_for(&s);
                let _ = theme.contrast_violations(4.5);
                let _ = theme.to_json_string();
            }
            let _ = Theme::from_json_bytes(s.as_bytes());
        }

        #[test]
        fn loader_never_panics_on_arbitrary_bytes(b: Vec<u8>) {
            let _ = Theme::from_json_bytes(&b);
        }

        // Any scope resolves deterministically, and a scope that cannot
        // match a rule prefix falls back to the editor foreground.
        #[test]
        fn style_for_is_deterministic(scope: String) {
            let theme = Theme::kestrel_night();
            prop_assert_eq!(theme.style_for(&scope), theme.style_for(&scope));
            // Trimming/casing the query must not change the answer.
            prop_assert_eq!(
                theme.style_for(&scope),
                theme.style_for(&format!("  {}  ", scope.to_uppercase()))
            );
        }

        // A theme with no rules paints everything in the editor foreground.
        #[test]
        fn rule_less_theme_always_falls_back(scope: String) {
            let theme = Theme {
                rules: Vec::new(),
                ..Theme::default()
            };
            prop_assert_eq!(
                theme.style_for(&scope),
                ResolvedStyle::plain(theme.ui.foreground)
            );
        }
    }

    #[test]
    fn validate_boundaries_are_exact_for_hand_built_themes() {
        // Name length is counted in chars, not bytes.
        let at_limit = Theme {
            name: "a".repeat(MAX_NAME_LEN),
            ..Theme::default()
        };
        at_limit.validate().unwrap();
        let over = Theme {
            name: "é".repeat(MAX_NAME_LEN + 1),
            ..Theme::default()
        };
        assert!(matches!(
            over.validate(),
            Err(ThemeError::NameTooLong {
                len: 129,
                max: MAX_NAME_LEN
            })
        ));

        // Scope selector length is in bytes; exactly at the limit passes.
        let ok_scope = Theme {
            rules: vec![ScopeRule::colored(
                "a".repeat(MAX_SCOPE_LEN),
                hex("#000000"),
            )],
            ..Theme::default()
        };
        ok_scope.validate().unwrap();
        let long_scope = Theme {
            rules: vec![ScopeRule::colored(
                "a".repeat(MAX_SCOPE_LEN + 1),
                hex("#000000"),
            )],
            ..Theme::default()
        };
        assert!(matches!(
            long_scope.validate(),
            Err(ThemeError::ScopeTooLong { index: 0, .. })
        ));

        // Rule count: exactly MAX_RULES passes, one more fails.
        let at_max_rules = Theme {
            rules: vec![ScopeRule::colored("keyword", hex("#000000")); MAX_RULES],
            ..Theme::default()
        };
        at_max_rules.validate().unwrap();
        let over_max_rules = Theme {
            rules: vec![ScopeRule::colored("keyword", hex("#000000")); MAX_RULES + 1],
            ..Theme::default()
        };
        assert!(matches!(
            over_max_rules.validate(),
            Err(ThemeError::TooManyRules { count, max: MAX_RULES }) if count == MAX_RULES + 1
        ));

        // Hand-built themes that skip loader normalization still fail on
        // an empty comma-separated part, naming the offending rule.
        let empty_part = Theme {
            rules: vec![
                ScopeRule::colored("keyword", hex("#000000")),
                ScopeRule::colored("keyword,,storage", hex("#000000")),
            ],
            ..Theme::default()
        };
        assert!(matches!(
            empty_part.validate(),
            Err(ThemeError::EmptyScope { index: 1 })
        ));

        let bad_version = Theme {
            format_version: 2,
            ..Theme::default()
        };
        assert!(matches!(
            bad_version.validate(),
            Err(ThemeError::UnsupportedVersion(2))
        ));
    }

    #[test]
    fn theme_error_displays_are_exact_and_sources_are_right() {
        let cases: Vec<(ThemeError, &str)> = vec![
            (ThemeError::NotAnObject, "theme JSON root must be an object"),
            (
                ThemeError::TooLarge { size: 5, max: 4 },
                "theme is 5 bytes, exceeding the 4-byte limit",
            ),
            (
                ThemeError::UnsupportedVersion(7),
                "unsupported theme formatVersion 7 (this build supports 1)",
            ),
            (ThemeError::EmptyName, "theme name is empty"),
            (
                ThemeError::NameTooLong { len: 129, max: 128 },
                "theme name is 129 chars, exceeding the 128-char limit",
            ),
            (
                ThemeError::TooManyRules { count: 4097, max: 4096 },
                "4097 scope rules exceeds the limit of 4096",
            ),
            (
                ThemeError::EmptyScope { index: 3 },
                "scope rule 3 has an empty scope",
            ),
            (
                ThemeError::ScopeTooLong { index: 2, len: 300, max: 256 },
                "scope rule 2 selector is 300 bytes, exceeding the 256-byte limit",
            ),
        ];
        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected, "{err:?}");
            assert!(std::error::Error::source(&err).is_none(), "{err}");
        }

        // The Json variant is the only one carrying a source.
        let err = Theme::from_json_str("{").unwrap_err();
        assert!(err.to_string().starts_with("invalid theme JSON: "), "{err}");
        assert!(std::error::Error::source(&err).is_some());

        // From<serde_json::Error> wraps as the Json variant.
        let serde_err = serde_json::from_str::<Theme>("{").unwrap_err();
        assert!(matches!(ThemeError::from(serde_err), ThemeError::Json(_)));
    }

    #[test]
    fn explicit_false_style_fields_override_generic_true() {
        let plain = ResolvedStyle::plain(hex("#f8f8f2"));
        assert_eq!(plain.foreground, hex("#f8f8f2"));
        assert!(!plain.bold && !plain.italic && !plain.underline);

        let theme = Theme::from_json_str(
            r##"{ "name": "X", "scopes": [
                { "scope": "keyword", "foreground": "#ff79c6", "bold": true, "italic": true, "underline": true },
                { "scope": "keyword.control.deep", "bold": true },
                { "scope": "keyword.control", "bold": false, "underline": false }
            ]}"##,
        )
        .unwrap();

        let control = theme.style_for("keyword.control");
        assert_eq!(control.foreground, hex("#ff79c6"));
        assert!(!control.bold, "specific explicit false beats generic true");
        assert!(control.italic, "unspecified field still cascades from generic");
        assert!(!control.underline);

        // Specificity beats recency for explicit false too: the later
        // generic false must not override the earlier specific true.
        let deep = theme.style_for("keyword.control.deep");
        assert!(deep.bold);
        assert!(!deep.underline);
    }

    #[test]
    fn contrast_audit_labels_caret_threshold_and_selection_fallback() {
        // Everything is white-on-white (ratio 1) except the caret at
        // #777777 on white (~4.48: below the 4.5 AA text bar, above the
        // 3.0 non-text bar): the caret must NOT be flagged at AA.
        let theme = Theme::from_json_str(
            r##"{ "name": "W",
                "ui": { "background": "#ffffff", "foreground": "#ffffff",
                        "caret": "#777777",
                        "selectionBackground": "#ffffff", "selectionForeground": null,
                        "currentLineBackground": "#ffffff",
                        "gutterBackground": "#ffffff",
                        "lineNumberForeground": "#ffffff",
                        "lineNumberActiveForeground": "#ffffff" },
                "scopes": [{ "scope": "comment", "foreground": "#ffffff" }] }"##,
        )
        .unwrap();
        assert_eq!(theme.ui.selection_foreground, None);
        let violations = theme.contrast_violations(MIN_CONTRAST_AA);
        let scopes: Vec<&str> = violations.iter().map(|v| v.scope.as_str()).collect();
        assert_eq!(
            scopes,
            [
                "ui.foreground",
                "ui.foreground (current line)",
                "ui.lineNumber",
                "ui.lineNumber",
                "ui.lineNumberActive",
                "ui.selection",
                "comment",
                "comment (current line)",
            ]
        );
        // ui.selection falls back to the editor foreground when the theme
        // sets no distinct selection foreground.
        let selection = violations.iter().find(|v| v.scope == "ui.selection").unwrap();
        assert_eq!(selection.foreground, theme.ui.foreground);
        assert_eq!(selection.background, theme.ui.selection_background);
        assert_eq!(selection.required, MIN_CONTRAST_AA);
        // The line-number color is audited against both backgrounds.
        let line_numbers: Vec<&ContrastViolation> = violations
            .iter()
            .filter(|v| v.scope == "ui.lineNumber")
            .collect();
        assert_eq!(line_numbers.len(), 2);
        assert_eq!(line_numbers[0].background, theme.ui.gutter_background);
        assert_eq!(line_numbers[1].background, theme.ui.background);
        // A ratio of exactly 1.0 meets a 1.0 requirement.
        assert!(theme.meets_contrast(1.0));
    }

    #[test]
    fn contrast_violation_display_format_is_stable() {
        let violation = ContrastViolation {
            scope: "comment".to_string(),
            foreground: hex("#111111"),
            background: hex("#222222"),
            ratio: 2.3456,
            required: 4.5,
        };
        assert_eq!(
            violation.to_string(),
            "comment: #111111 on #222222 is 2.35:1 (needs 4.5:1)"
        );
    }

    #[test]
    fn serde_spellings_stay_camel_case_and_unknown_fields_are_ignored() {
        assert_eq!(serde_json::to_string(&Appearance::Dark).unwrap(), "\"dark\"");
        assert_eq!(serde_json::to_string(&Appearance::Light).unwrap(), "\"light\"");

        let value: serde_json::Value =
            serde_json::from_str(&Theme::default().to_json_string().unwrap()).unwrap();
        assert_eq!(value["formatVersion"], 1);
        assert_eq!(value["highContrast"], false);
        assert_eq!(value["appearance"], "dark");
        assert_eq!(value["scopes"], serde_json::json!([]));
        let ui = value["ui"].as_object().unwrap();
        assert!(ui.contains_key("selectionForeground"));
        assert!(ui.contains_key("currentLineBackground"));
        assert!(ui.contains_key("lineNumberActiveForeground"));
        assert!(ui.keys().all(|k| !k.contains('_')), "ui keys: {keys:?}", keys = ui.keys().collect::<Vec<_>>());

        // ScopeRule::colored serialises only scope + foreground; absent
        // style fields stay absent rather than becoming nulls.
        let rule = ScopeRule::colored("keyword", hex("#ff79c6"));
        assert_eq!(rule.bold, None);
        assert_eq!(
            serde_json::to_value(&rule).unwrap(),
            serde_json::json!({ "scope": "keyword", "foreground": "#ff79c6" })
        );
        let parsed: ScopeRule = serde_json::from_str(r##"{ "scope": "keyword" }"##).unwrap();
        assert_eq!(
            parsed,
            ScopeRule {
                scope: "keyword".to_string(),
                foreground: None,
                bold: None,
                italic: None,
                underline: None,
            }
        );

        // Unknown fields at every level degrade gracefully (documented).
        let theme = Theme::from_json_str(
            r##"{ "name": "X", "futureField": 123,
                 "ui": { "futureUi": true, "background": "#000000" },
                 "scopes": [{ "scope": "keyword", "futureRule": 1 }] }"##,
        )
        .unwrap();
        assert_eq!(theme.ui.background, hex("#000000"));
        assert_eq!(theme.rules.len(), 1);
    }

    #[test]
    fn from_json_bytes_parses_valid_input_and_metadata_fields() {
        let text = r##"{ "name": "Bytes", "appearance": "light", "highContrast": true }"##;
        let from_bytes = Theme::from_json_bytes(text.as_bytes()).unwrap();
        let from_str = Theme::from_json_str(text).unwrap();
        assert_eq!(from_bytes, from_str);
        assert_eq!(from_bytes.appearance, Appearance::Light);
        assert!(from_bytes.high_contrast);
        assert_eq!(from_bytes.name, "Bytes");
    }
}
