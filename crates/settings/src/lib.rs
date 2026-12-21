//! Settings: the user settings file, defaults, per-language overrides.
//!
//! Settings are JSONC (comments and trailing commas allowed — see
//! [`jsonc`]) organised in layers with increasing precedence:
//!
//! ```text
//! coded defaults  <  user settings  <  project settings
//! ```
//!
//! [`layers::SettingsStack`] parses each layer, deep-merges them (objects
//! merge key by key, scalars and arrays replace, `null` clears a key back
//! to the layer below) and decodes the result into [`Settings`] with
//! errors that name the layer, the key path and the exact source span.
//! Per-language overrides live under `languages.<name>` and resolve
//! through [`Settings::for_language`]; [`Settings::json_schema`] emits the
//! JSON Schema an editor uses to complete and validate a settings file.
//!
//! # Examples
//!
//! ```
//! use kestrel_settings::SettingsStack;
//!
//! let mut stack = SettingsStack::new();
//! stack
//!     .set_user_text("{ \"tab_width\": 2, \"languages\": { \"rust\": { \"tab_width\": 4 } } }")
//!     .unwrap();
//! let settings = stack.resolve().unwrap();
//! assert_eq!(settings.tab_width, 2);
//! assert_eq!(settings.for_language("rust").tab_width, 4);
//! assert_eq!(settings.for_language("swift").tab_width, 2);
//! ```

pub mod jsonc;
// `SettingsError` is an owned, plain struct (layer/path/message strings
// plus a span). It is only produced on settings load/reload — never on
// the frame path — so its size is not worth boxing the public API for.
#[allow(clippy::result_large_err)]
pub mod layers;

pub use layers::{LayerKind, ReloadReport, SettingsError, SettingsErrorKind, SettingsStack};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Smallest accepted `tab_width` (top-level and per-language).
pub const MIN_TAB_WIDTH: u32 = 1;
/// Largest accepted `tab_width` (top-level and per-language).
pub const MAX_TAB_WIDTH: u32 = 32;
/// Smallest accepted `font_size`.
pub const MIN_FONT_SIZE: f32 = 4.0;
/// Largest accepted `font_size`.
pub const MAX_FONT_SIZE: f32 = 144.0;

/// Full editor settings after all layers have been merged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Spaces per tab stop (1–32).
    pub tab_width: u32,
    /// UI/editor font size in points (4–144).
    pub font_size: f32,
    /// Theme name, e.g. `"Kestrel Night"`.
    pub theme: String,
    /// Whether Vim mode starts enabled.
    pub vim_mode: bool,
    /// Whether long lines soft-wrap.
    pub soft_wrap: bool,
    /// Default formatter command for runs that do not override it
    /// per language, e.g. `"rustfmt"`. `None` means no default formatter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formatter: Option<String>,
    /// Default language-server settings, refined per language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp: Option<LspSettings>,
    /// Per-language overrides keyed by lower-cased language name.
    #[serde(default, skip_serializing_if = "is_empty_languages")]
    pub languages: BTreeMap<String, LanguageOverride>,
}

fn is_empty_languages(languages: &BTreeMap<String, LanguageOverride>) -> bool {
    languages.is_empty()
}

/// Language-server settings shared by all languages unless a
/// per-language [`LspOverride`] refines them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LspSettings {
    /// Whether language servers run at all. Defaults to `true`.
    pub enabled: bool,
    /// Server executable, when not discovered from the project/registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Extra arguments passed to the server executable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

impl Default for LspSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            command: None,
            args: Vec::new(),
        }
    }
}

/// Partial per-language overrides. Every field is optional; an absent
/// field inherits from the top level (see [`Settings::for_language`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanguageOverride {
    /// Tab width for this language only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_width: Option<u32>,
    /// Formatter command for this language only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formatter: Option<String>,
    /// Language-server refinements for this language only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp: Option<LspOverride>,
}

/// Partial language-server overrides for one language. Fields that are
/// `Some` refine the top-level [`LspSettings`]; `enabled: false` turns
/// language servers off for that language alone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LspOverride {
    /// Overrides `LspSettings::enabled` for this language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Overrides `LspSettings::command` for this language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Replaces (does not extend) `LspSettings::args` for this language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
}

/// The fully resolved settings for one language: every
/// [`LanguageOverride`] field already folded over the top level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveLanguageSettings {
    /// Lower-cased language name this resolution is for.
    pub language: String,
    /// Effective tab width.
    pub tab_width: u32,
    /// Effective formatter command, if any applies.
    pub formatter: Option<String>,
    /// Whether the language server is enabled for this language.
    pub lsp_enabled: bool,
    /// Effective language-server executable, if configured.
    pub lsp_command: Option<String>,
    /// Effective language-server arguments (language override replaces
    /// the top-level list wholesale).
    pub lsp_args: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            tab_width: 4,
            font_size: 14.0,
            theme: "Kestrel Night".to_string(),
            vim_mode: false,
            soft_wrap: true,
            formatter: None,
            lsp: None,
            languages: BTreeMap::new(),
        }
    }
}

impl Settings {
    /// Resolves the effective settings for `language`
    /// (case-insensitive; unknown languages get the top-level values).
    pub fn for_language(&self, language: &str) -> EffectiveLanguageSettings {
        let name = language.to_lowercase();
        let overrides = self.languages.get(&name);
        let top_lsp = self.lsp.clone().unwrap_or_default();
        let (mut lsp_enabled, mut lsp_command, mut lsp_args) =
            (top_lsp.enabled, top_lsp.command, top_lsp.args);
        if let Some(lsp) = overrides.and_then(|o| o.lsp.as_ref()) {
            if let Some(enabled) = lsp.enabled {
                lsp_enabled = enabled;
            }
            if let Some(command) = &lsp.command {
                lsp_command = Some(command.clone());
            }
            if let Some(args) = &lsp.args {
                lsp_args = args.clone();
            }
        }
        EffectiveLanguageSettings {
            language: name,
            tab_width: overrides
                .and_then(|o| o.tab_width)
                .unwrap_or(self.tab_width),
            formatter: overrides
                .and_then(|o| o.formatter.clone())
                .or_else(|| self.formatter.clone()),
            lsp_enabled,
            lsp_command,
            lsp_args,
        }
    }

    /// Parses a single JSONC settings document strictly: comments and
    /// trailing commas are accepted, unknown keys and out-of-range
    /// values are errors carrying the layer name, key path and source
    /// span. This is [`layers::SettingsStack`] with only a user layer.
    #[allow(clippy::result_large_err)] // see the note on `pub mod layers`
    pub fn from_jsonc(text: &str) -> Result<Settings, SettingsError> {
        let mut stack = SettingsStack::new();
        stack.set_user_text(text)?;
        stack.resolve()
    }

    /// Emits the JSON Schema (draft 2020-12) describing a settings file,
    /// for editor completion and validation. Unknown keys are rejected
    /// (`additionalProperties: false`) at every level, `languages.<name>`
    /// accepts any language name, and every field may be `null` to clear
    /// a lower layer's value.
    pub fn json_schema() -> serde_json::Value {
        json_schema()
    }

    /// Clamps the numeric fields a lenient parse can produce (see
    /// [`parse`]): zero tab widths become [`MIN_TAB_WIDTH`] and a
    /// non-positive/non-finite font size becomes the default, so the
    /// settings model never hands out a size layout code must re-check.
    fn sanitize_numeric_fields(&mut self) {
        self.tab_width = self.tab_width.max(MIN_TAB_WIDTH);
        if !self.font_size.is_finite() || self.font_size <= 0.0 {
            self.font_size = Self::default().font_size;
        }
        for language in self.languages.values_mut() {
            if let Some(tab_width) = language.tab_width {
                language.tab_width = Some(tab_width.max(MIN_TAB_WIDTH));
            }
        }
    }

    /// Normalises language keys to lower case, merging keys that differ
    /// only by case (later entry in iteration order wins per field).
    pub(crate) fn normalize_languages(&mut self) {
        let taken = std::mem::take(&mut self.languages);
        for (name, overrides) in taken {
            let key = name.to_lowercase();
            match self.languages.get_mut(&key) {
                Some(existing) => merge_language_override(existing, &overrides),
                None => {
                    self.languages.insert(key, overrides);
                }
            }
        }
    }
}

fn merge_language_override(into: &mut LanguageOverride, from: &LanguageOverride) {
    if from.tab_width.is_some() {
        into.tab_width = from.tab_width;
    }
    if from.formatter.is_some() {
        into.formatter.clone_from(&from.formatter);
    }
    if from.lsp.is_some() {
        into.lsp.clone_from(&from.lsp);
    }
}

/// Parses a settings file. Missing keys fall back to defaults.
///
/// Legacy lenient entry point kept for existing callers: the input may
/// now be JSONC (comments, trailing commas, BOM, per-language sections),
/// but the error type is still `serde_json::Error`. Unlike the strict
/// layered path (which rejects out-of-range values), this entry point
/// sanitizes the numeric fields it hands out so they can never be zero
/// or negative: `tab_width` (top-level and per-language) is clamped to
/// at least [`MIN_TAB_WIDTH`], and a non-positive or non-finite
/// `font_size` falls back to the default. New code should use
/// [`Settings::from_jsonc`] or [`SettingsStack`] for precise,
/// span-carrying errors.
pub fn parse(json: &str) -> Result<Settings, serde_json::Error> {
    let parsed = jsonc::parse(json).map_err(|e| {
        serde_json::Error::io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    })?;
    let value = parsed.value.to_serde_value();
    let mut settings: Settings = serde_json::from_value(value)?;
    settings.normalize_languages();
    settings.sanitize_numeric_fields();
    Ok(settings)
}

/// Emits the JSON Schema for a Kestrel settings file; see
/// [`Settings::json_schema`].
pub fn json_schema() -> serde_json::Value {
    let defaults = Settings::default();
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://kestrel.dev/schemas/settings.json",
        "title": "Kestrel Settings",
        "description": "Kestrel editor settings (JSONC: comments and trailing commas allowed). \
                        Layers merge defaults < user < project; null clears a lower layer's value.",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "tab_width": {
                "type": ["integer", "null"],
                "minimum": MIN_TAB_WIDTH,
                "maximum": MAX_TAB_WIDTH,
                "default": defaults.tab_width,
                "description": "Spaces per tab stop."
            },
            "font_size": {
                "type": ["number", "null"],
                "minimum": MIN_FONT_SIZE,
                "maximum": MAX_FONT_SIZE,
                "default": defaults.font_size,
                "description": "Font size in points."
            },
            "theme": {
                "type": ["string", "null"],
                "minLength": 1,
                "default": defaults.theme,
                "description": "Theme name."
            },
            "vim_mode": {
                "type": ["boolean", "null"],
                "default": defaults.vim_mode,
                "description": "Start in Vim mode."
            },
            "soft_wrap": {
                "type": ["boolean", "null"],
                "default": defaults.soft_wrap,
                "description": "Soft-wrap long lines."
            },
            "formatter": {
                "type": ["string", "null"],
                "minLength": 1,
                "description": "Default formatter command, e.g. \"rustfmt\"."
            },
            "lsp": { "$ref": "#/$defs/lspSettingsOrNull" },
            "languages": {
                "type": ["object", "null"],
                "description": "Per-language overrides keyed by language name.",
                "additionalProperties": { "$ref": "#/$defs/languageOverride" }
            }
        },
        "$defs": {
            "languageOverride": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "tab_width": {
                        "type": ["integer", "null"],
                        "minimum": MIN_TAB_WIDTH,
                        "maximum": MAX_TAB_WIDTH,
                        "description": "Tab width for this language."
                    },
                    "formatter": {
                        "type": ["string", "null"],
                        "minLength": 1,
                        "description": "Formatter command for this language."
                    },
                    "lsp": { "$ref": "#/$defs/lspOverrideOrNull" }
                }
            },
            "lspSettings": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "enabled": {
                        "type": ["boolean", "null"],
                        "default": true,
                        "description": "Whether language servers run."
                    },
                    "command": {
                        "type": ["string", "null"],
                        "minLength": 1,
                        "description": "Language server executable."
                    },
                    "args": {
                        "type": ["array", "null"],
                        "items": { "type": "string" },
                        "description": "Arguments for the language server."
                    }
                }
            },
            "lspSettingsOrNull": {
                "anyOf": [
                    { "$ref": "#/$defs/lspSettings" },
                    { "type": "null" }
                ]
            },
            "lspOverride": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "enabled": {
                        "type": ["boolean", "null"],
                        "description": "Enable language servers for this language."
                    },
                    "command": {
                        "type": ["string", "null"],
                        "minLength": 1,
                        "description": "Language server executable for this language."
                    },
                    "args": {
                        "type": ["array", "null"],
                        "items": { "type": "string" },
                        "description": "Arguments replacing the top-level list for this language."
                    }
                }
            },
            "lspOverrideOrNull": {
                "anyOf": [
                    { "$ref": "#/$defs/lspOverride" },
                    { "type": "null" }
                ]
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_settings_use_defaults() {
        let s = parse(r#"{ "vim_mode": true, "tab_width": 2 }"#).unwrap();
        assert!(s.vim_mode);
        assert_eq!(s.tab_width, 2);
        assert_eq!(s.theme, Settings::default().theme);
    }

    #[test]
    fn legacy_parse_accepts_jsonc_and_languages() {
        let s = parse(
            "{\n // prefs\n \"tab_width\": 2,\n \"languages\": { \"Rust\": { \"tab_width\": 8, }, },\n}",
        )
        .unwrap();
        assert_eq!(s.tab_width, 2);
        assert_eq!(s.for_language("rust").tab_width, 8);
        assert!(s.languages.contains_key("rust"));
    }

    #[test]
    fn legacy_parse_still_rejects_garbage() {
        assert!(parse("{oops").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn legacy_parse_accepts_line_and_block_comments() {
        let s = parse("// hi\n{\"vim_mode\": true}").unwrap();
        assert!(s.vim_mode);
        let s = parse("{\"vim_mode\": /*x*/ true}").unwrap();
        assert!(s.vim_mode);
        let s = parse("/* before */ {\"tab_width\": 2} /* after */").unwrap();
        assert_eq!(s.tab_width, 2);
    }

    #[test]
    fn legacy_parse_comments_do_not_touch_string_literals() {
        // `//` inside a string is data, not a comment opener.
        let s = parse(r#"{"formatter": "http://x"}"#).unwrap();
        assert_eq!(s.formatter.as_deref(), Some("http://x"));
        // An escaped quote does not end the string, so the `//` after it
        // is still string content.
        let s = parse(r#"{"theme": "a\"//b"}"#).unwrap();
        assert_eq!(s.theme, "a\"//b");
        // A block-comment opener inside a string is data too.
        let s = parse(r#"{"theme": "a/*b*/c"}"#).unwrap();
        assert_eq!(s.theme, "a/*b*/c");
    }

    #[test]
    fn legacy_parse_unterminated_block_comment_errors() {
        assert!(parse("/* never closed {\"tab_width\": 2}").is_err());
        assert!(parse("{\"tab_width\": 2 /* oops }").is_err());
    }

    #[test]
    fn legacy_parse_sanitizes_numeric_fields() {
        let s = parse(r#"{"tab_width": 0}"#).unwrap();
        assert_eq!(s.tab_width, MIN_TAB_WIDTH);

        let s = parse(r#"{"languages": {"rust": {"tab_width": 0}}}"#).unwrap();
        assert_eq!(s.for_language("rust").tab_width, MIN_TAB_WIDTH);

        for font_size in ["0", "-1", "-2.5"] {
            let s = parse(&format!(r#"{{"font_size": {font_size}}}"#)).unwrap();
            assert_eq!(
                s.font_size,
                Settings::default().font_size,
                "font_size {font_size}"
            );
        }

        // In-range values pass through untouched.
        let s = parse(r#"{"tab_width": 8, "font_size": 20.0}"#).unwrap();
        assert_eq!(s.tab_width, 8);
        assert_eq!(s.font_size, 20.0);
    }

    #[test]
    fn for_language_falls_back_to_top_level() {
        let s = Settings {
            tab_width: 3,
            formatter: Some("prettier".to_string()),
            lsp: Some(LspSettings {
                enabled: true,
                command: Some("typescript-language-server".to_string()),
                args: vec!["--stdio".to_string()],
            }),
            ..Default::default()
        };
        let eff = s.for_language("TypeScript");
        assert_eq!(eff.language, "typescript");
        assert_eq!(eff.tab_width, 3);
        assert_eq!(eff.formatter.as_deref(), Some("prettier"));
        assert!(eff.lsp_enabled);
        assert_eq!(
            eff.lsp_command.as_deref(),
            Some("typescript-language-server")
        );
        assert_eq!(eff.lsp_args, vec!["--stdio".to_string()]);
    }

    #[test]
    fn for_language_applies_partial_lsp_override() {
        let mut s = Settings {
            lsp: Some(LspSettings {
                enabled: true,
                command: Some("sourcekit-lsp".to_string()),
                args: vec!["--mode".to_string()],
            }),
            ..Default::default()
        };
        s.languages.insert(
            "swift".to_string(),
            LanguageOverride {
                tab_width: Some(4),
                formatter: Some("swift-format".to_string()),
                lsp: Some(LspOverride {
                    enabled: Some(false),
                    command: None,
                    args: Some(vec![]),
                }),
            },
        );
        let eff = s.for_language("swift");
        assert_eq!(eff.tab_width, 4);
        assert_eq!(eff.formatter.as_deref(), Some("swift-format"));
        assert!(!eff.lsp_enabled);
        // Command inherited, args replaced wholesale.
        assert_eq!(eff.lsp_command.as_deref(), Some("sourcekit-lsp"));
        assert!(eff.lsp_args.is_empty());
    }

    #[test]
    fn serde_round_trip_preserves_languages() {
        let mut s = Settings::default();
        s.languages.insert(
            "rust".to_string(),
            LanguageOverride {
                tab_width: Some(4),
                formatter: Some("rustfmt".to_string()),
                lsp: None,
            },
        );
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn schema_describes_the_whole_file() {
        let schema = Settings::json_schema();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let props = &schema["properties"];
        for key in [
            "tab_width",
            "font_size",
            "theme",
            "vim_mode",
            "soft_wrap",
            "formatter",
            "lsp",
            "languages",
        ] {
            assert!(props.get(key).is_some(), "missing property {key}");
        }
        // Defaults in the schema must not drift from the code defaults.
        let defaults = Settings::default();
        assert_eq!(props["tab_width"]["default"], defaults.tab_width);
        assert_eq!(props["font_size"]["default"], 14.0);
        assert_eq!(props["theme"]["default"], "Kestrel Night");
        assert_eq!(props["vim_mode"]["default"], false);
        assert_eq!(props["soft_wrap"]["default"], true);
        assert_eq!(props["tab_width"]["minimum"], MIN_TAB_WIDTH);
        assert_eq!(props["tab_width"]["maximum"], MAX_TAB_WIDTH);
        // Per-language overrides accept any language name.
        assert_eq!(
            schema["properties"]["languages"]["additionalProperties"]["$ref"],
            "#/$defs/languageOverride"
        );
        let language_override = &schema["$defs"]["languageOverride"];
        assert_eq!(language_override["additionalProperties"], false);
        for key in ["tab_width", "formatter", "lsp"] {
            assert!(
                language_override["properties"].get(key).is_some(),
                "missing languageOverride.{key}"
            );
        }
        let lsp_settings = &schema["$defs"]["lspSettings"];
        assert_eq!(lsp_settings["additionalProperties"], false);
        assert_eq!(lsp_settings["properties"]["enabled"]["default"], true);
        // The free function and the associated function agree.
        assert_eq!(json_schema(), schema);
        // And the schema itself is valid JSON text.
        assert!(serde_json::to_string(&schema).is_ok());
    }

    #[test]
    fn from_jsonc_is_strict_where_legacy_parse_is_lenient() {
        // Strict entry point: unknown keys and bad values are precise errors.
        let err = Settings::from_jsonc("{ \"tab_widt\": 2 }").unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::UnknownKey);
        assert_eq!(err.layer, "user");
        assert_eq!(err.path, "tab_widt");
        let err = Settings::from_jsonc("{ \"font_size\": 1000 }").unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::InvalidValue);
        assert_eq!(err.path, "font_size");

        // The legacy lenient entry point ignores unknown keys…
        let s = parse("{ \"future_key\": 1, \"tab_width\": 2 }").unwrap();
        assert_eq!(s.tab_width, 2);
        // …but still rejects wrong-typed values.
        assert!(parse("{ \"tab_width\": \"four\" }").is_err());
    }

    #[test]
    fn for_language_without_any_lsp_config_defaults_enabled() {
        let s = Settings::default();
        assert_eq!(s.lsp, None);
        let eff = s.for_language("rust");
        assert!(eff.lsp_enabled, "LspSettings::default enables servers");
        assert_eq!(eff.lsp_command, None);
        assert!(eff.lsp_args.is_empty());
        assert_eq!(eff.formatter, None);
        // Empty language name resolves to the top level without panicking.
        assert_eq!(s.for_language("").tab_width, s.tab_width);
    }

    #[test]
    fn legacy_parse_merges_case_duplicate_languages() {
        let s = parse(
            "{ \"languages\": { \"Rust\": { \"tab_width\": 2 }, \"rust\": { \"formatter\": \"rustfmt\" } } }",
        )
        .unwrap();
        assert_eq!(s.languages.len(), 1, "case duplicates merge: {:?}", s.languages);
        let eff = s.for_language("RUST");
        assert_eq!(eff.tab_width, 2, "field from the first spelling survives");
        assert_eq!(eff.formatter.as_deref(), Some("rustfmt"));

        // The entry later in iteration (BTreeMap) order wins a scalar clash.
        let s = parse("{ \"languages\": { \"Rust\": { \"tab_width\": 2 }, \"rust\": { \"tab_width\": 8 } } }")
            .unwrap();
        assert_eq!(s.for_language("rust").tab_width, 8);
    }

    #[test]
    fn schema_refs_resolve_and_every_field_allows_null() {
        fn collect_refs(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, v) in map {
                        if key == "$ref" {
                            out.push(v.as_str().unwrap().to_string());
                        }
                        collect_refs(v, out);
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        collect_refs(item, out);
                    }
                }
                _ => {}
            }
        }
        let schema = Settings::json_schema();
        let defs = schema["$defs"].as_object().unwrap();
        for name in [
            "languageOverride",
            "lspSettings",
            "lspSettingsOrNull",
            "lspOverride",
            "lspOverrideOrNull",
        ] {
            assert!(defs.contains_key(name), "missing $defs/{name}");
        }
        let mut refs = Vec::new();
        collect_refs(&schema, &mut refs);
        assert!(!refs.is_empty());
        for reference in &refs {
            let target = reference
                .strip_prefix("#/$defs/")
                .unwrap_or_else(|| panic!("ref {reference} escapes $defs"));
            assert!(defs.contains_key(target), "dangling ref {reference}");
        }
        // Every documented field accepts null so it can clear a lower layer.
        let type_allows_null = |v: &serde_json::Value| {
            v.get("type")
                .and_then(|t| t.as_array())
                .is_some_and(|arr| arr.iter().any(|t| t == "null"))
        };
        for (key, prop) in schema["properties"].as_object().unwrap() {
            if key == "lsp" {
                continue; // via lspSettingsOrNull anyOf
            }
            assert!(type_allows_null(prop), "properties.{key} must allow null");
        }
        for def in ["languageOverride", "lspSettings", "lspOverride"] {
            for (key, prop) in schema["$defs"][def]["properties"].as_object().unwrap() {
                if key == "lsp" {
                    continue;
                }
                assert!(type_allows_null(prop), "$defs.{def}.properties.{key} must allow null");
            }
        }
        let lang = &schema["$defs"]["languageOverride"]["properties"];
        assert_eq!(lang["tab_width"]["minimum"], MIN_TAB_WIDTH);
        assert_eq!(lang["tab_width"]["maximum"], MAX_TAB_WIDTH);
        assert_eq!(lang["formatter"]["minLength"], 1);
        assert_eq!(schema["properties"]["theme"]["minLength"], 1);
        assert_eq!(schema["$defs"]["lspSettings"]["properties"]["enabled"]["default"], true);
    }

    #[test]
    fn serialization_skips_absent_optionals() {
        let value = serde_json::to_value(Settings::default()).unwrap();
        let keys: std::collections::BTreeSet<&str> =
            value.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["font_size", "soft_wrap", "tab_width", "theme", "vim_mode"]
                .into_iter()
                .collect()
        );

        // LspSettings::default serialises only `enabled`.
        let lsp = serde_json::to_value(LspSettings::default()).unwrap();
        assert_eq!(lsp, serde_json::json!({ "enabled": true }));

        // A fully-absent language override is an empty object, not nulls.
        let lang = serde_json::to_value(LanguageOverride::default()).unwrap();
        assert_eq!(lang, serde_json::json!({}));
        let override_empty = serde_json::to_value(LspOverride::default()).unwrap();
        assert_eq!(override_empty, serde_json::json!({}));
    }
}
