//! Layered settings: coded defaults < user < project, with per-language
//! overrides and atomic live reload.
//!
//! Merge rules, applied from the lowest layer up:
//!
//! * objects merge key by key (deep merge), so a project file can set
//!   `languages.rust.formatter` without disturbing the user's
//!   `languages.rust.tab_width`;
//! * scalars and arrays replace wholesale (arrays never concatenate);
//! * a `null` value clears the key, falling back to the layer below
//!   (or to the coded default);
//! * language names under `languages` are case-insensitive and stored
//!   lower-cased, so `"Rust"` in one layer and `"rust"` in the next
//!   merge into one entry.
//!
//! Every layer is validated on its own as it is loaded — unknown keys,
//! wrong types and out-of-range values are errors even when a higher
//! layer would have shadowed them — and errors name the layer, the
//! dotted key path and the exact source span
//! (`user: languages.rust.tab_width at line 4 column 21: …`).
//!
//! Live reload is atomic: [`SettingsStack::reload_user_text`] and
//! friends parse and fully resolve a candidate stack first and only
//! swap the layer in when that succeeds, returning a
//! [`ReloadReport`] listing the effective keys that changed. On error
//! the previous layer is untouched. Watching files for changes is the
//! shell's job; the core provides the reload primitive it calls.
//!
//! # Examples
//!
//! ```
//! use kestrel_settings::SettingsStack;
//!
//! let mut stack = SettingsStack::new();
//! stack.set_user_text("{ \"tab_width\": 2, \"vim_mode\": true }").unwrap();
//! stack.set_project_text("{ \"tab_width\": 8 }").unwrap();
//! let settings = stack.resolve().unwrap();
//! assert_eq!(settings.tab_width, 8); // project wins
//! assert!(settings.vim_mode); // …but user keys it doesn't mention survive
//!
//! let report = stack.reload_project_text("{ \"tab_width\": 3 }").unwrap();
//! assert_eq!(report.changed_keys, ["tab_width"]);
//! assert_eq!(report.settings.tab_width, 3);
//! ```

use crate::jsonc::{JsoncNumber, JsoncValue, Span, Spanned};
use crate::{
    EffectiveLanguageSettings, LspOverride, LspSettings, Settings, MAX_FONT_SIZE, MAX_TAB_WIDTH,
    MIN_FONT_SIZE, MIN_TAB_WIDTH,
};
use std::collections::BTreeMap;
use std::path::Path;

/// Which file-backed layer [`SettingsStack::reload_file`] targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerKind {
    /// The user's settings file.
    User,
    /// The project's (per-worktree) settings file.
    Project,
}

impl LayerKind {
    /// Short name used in error messages (`"user"` / `"project"`).
    pub fn name(self) -> &'static str {
        match self {
            LayerKind::User => "user",
            LayerKind::Project => "project",
        }
    }
}

/// The category of a [`SettingsError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsErrorKind {
    /// The layer is not valid JSONC.
    Parse,
    /// A key that does not exist at that level of the settings tree.
    UnknownKey,
    /// A value of the wrong JSON type for its setting.
    TypeMismatch {
        /// What the setting expects, e.g. `"integer"`.
        expected: &'static str,
        /// What was found, e.g. `"string"`.
        found: &'static str,
    },
    /// A value of the right type but outside the accepted range
    /// (e.g. `tab_width: 0`, an empty `theme`, a bad language name).
    InvalidValue,
    /// Reading a layer file failed.
    Io,
}

/// An error in a settings layer, with enough context to underline the
/// offending text in an editor: which layer, which key path, and the
/// exact source span (byte offsets plus 1-based line/column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsError {
    /// The category of the failure.
    pub kind: SettingsErrorKind,
    /// Layer the error came from: `"user"`, `"project"`, a file path,
    /// or `"defaults"`.
    pub layer: String,
    /// Dotted key path, e.g. `"languages.rust.tab_width"`;
    /// `"$"` for the document root.
    pub path: String,
    /// Where in the layer file the problem is, when it has a source
    /// location (always the case for [`SettingsErrorKind::Parse`] and
    /// for key/value errors in a parsed layer).
    pub span: Option<Span>,
    /// Human-readable explanation.
    pub message: String,
}

impl SettingsError {
    fn new(
        kind: SettingsErrorKind,
        layer: impl Into<String>,
        path: impl Into<String>,
        span: Option<Span>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            layer: layer.into(),
            path: path.into(),
            // An UNKNOWN span means "no source location".
            span: span.filter(|s| s.is_known()),
            message: message.into(),
        }
    }

    fn parse(layer: &str, error: &crate::jsonc::JsoncError) -> Self {
        Self {
            kind: SettingsErrorKind::Parse,
            layer: layer.to_string(),
            path: "$".to_string(),
            span: Some(error.span()),
            message: error.message().to_string(),
        }
    }

    /// 1-based line of the error in its layer file, if known.
    pub fn line(&self) -> Option<u32> {
        self.span.filter(|s| s.is_known()).map(|s| s.start_line)
    }

    /// 1-based column (in chars) of the error in its layer file, if known.
    pub fn column(&self) -> Option<u32> {
        self.span.filter(|s| s.is_known()).map(|s| s.start_col)
    }
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.line(), self.column()) {
            (Some(line), Some(col)) => write!(
                f,
                "{}: {} at line {} column {}: {}",
                self.layer, self.path, line, col, self.message
            ),
            _ => write!(f, "{}: {}: {}", self.layer, self.path, self.message),
        }
    }
}

impl std::error::Error for SettingsError {}

/// The outcome of an atomic live reload: the newly resolved settings
/// plus the effective keys whose values changed (sorted, dotted paths
/// like `"tab_width"` or `"languages.rust.formatter"`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReloadReport {
    /// Effective settings after the reload.
    pub settings: Settings,
    /// Sorted dotted paths whose effective values changed.
    pub changed_keys: Vec<String>,
}

/// A stack of settings layers: coded defaults under an optional user
/// layer under an optional project layer. See the module docs for the
/// merge rules. Loading a layer validates it immediately and leaves
/// the previous layer in place on error.
#[derive(Debug, Clone)]
pub struct SettingsStack {
    defaults: Settings,
    user: Option<ParsedLayer>,
    project: Option<ParsedLayer>,
}

#[derive(Debug, Clone)]
struct ParsedLayer {
    name: String,
    text: String,
    root: Spanned<JsoncValue>,
}

impl SettingsStack {
    /// An empty stack: only the coded [`Settings::default`] layer.
    pub fn new() -> Self {
        Self {
            defaults: Settings::default(),
            user: None,
            project: None,
        }
    }

    /// A stack whose bottom layer is `defaults` instead of
    /// [`Settings::default`].
    pub fn with_defaults(defaults: Settings) -> Self {
        Self {
            defaults,
            user: None,
            project: None,
        }
    }

    /// The coded bottom layer of this stack.
    pub fn defaults(&self) -> &Settings {
        &self.defaults
    }

    /// The current user-layer source text, if one is loaded.
    pub fn user_text(&self) -> Option<&str> {
        self.user.as_ref().map(|l| l.text.as_str())
    }

    /// The current project-layer source text, if one is loaded.
    pub fn project_text(&self) -> Option<&str> {
        self.project.as_ref().map(|l| l.text.as_str())
    }

    /// Loads (or replaces) the user layer from JSONC text. The layer is
    /// parsed and validated eagerly; on error the previous user layer
    /// is kept. Errors are reported against the `"user"` layer.
    pub fn set_user_text(&mut self, text: &str) -> Result<(), SettingsError> {
        self.set_layer(LayerKind::User, "user", text)
    }

    /// Loads (or replaces) the project layer from JSONC text; see
    /// [`SettingsStack::set_user_text`]. Errors are reported against
    /// the `"project"` layer.
    pub fn set_project_text(&mut self, text: &str) -> Result<(), SettingsError> {
        self.set_layer(LayerKind::Project, "project", text)
    }

    fn set_layer(&mut self, kind: LayerKind, name: &str, text: &str) -> Result<(), SettingsError> {
        let layer = parse_and_validate(name, text, &self.defaults)?;
        match kind {
            LayerKind::User => self.user = Some(layer),
            LayerKind::Project => self.project = Some(layer),
        }
        Ok(())
    }

    /// Merges all layers over the defaults and decodes the result.
    /// Layers were validated when loaded, so this fails only if the
    /// coded defaults themselves are out of range.
    pub fn resolve(&self) -> Result<Settings, SettingsError> {
        let mut merged: Option<MergedNode> = None;
        for layer in [&self.user, &self.project] {
            let Some(layer) = layer else { continue };
            let node = node_from(&layer.name, &layer.root, "");
            merged = Some(match merged {
                None => node,
                Some(base) => merge_nodes(base, node).unwrap_or_else(|| {
                    // A layer root is an object (validated), and merging
                    // two objects cannot clear to nothing.
                    node_from(&layer.name, &layer.root, "")
                }),
            });
        }
        match merged {
            None => Ok(self.defaults.clone()),
            Some(node) => decode_root(&prune_nulls(node), &self.defaults),
        }
    }

    /// The effective settings for `language` after resolving all
    /// layers; see [`Settings::for_language`].
    pub fn effective_for_language(
        &self,
        language: &str,
    ) -> Result<EffectiveLanguageSettings, SettingsError> {
        Ok(self.resolve()?.for_language(language))
    }

    /// Atomically replaces the user layer with new JSONC text (live
    /// reload): the candidate stack is fully resolved first, and the
    /// layer is swapped in only on success. Returns the keys whose
    /// effective values changed. On error nothing changes.
    pub fn reload_user_text(&mut self, text: &str) -> Result<ReloadReport, SettingsError> {
        self.reload(LayerKind::User, "user", text)
    }

    /// Atomically replaces the project layer; see
    /// [`SettingsStack::reload_user_text`].
    pub fn reload_project_text(&mut self, text: &str) -> Result<ReloadReport, SettingsError> {
        self.reload(LayerKind::Project, "project", text)
    }

    fn reload(
        &mut self,
        kind: LayerKind,
        name: &str,
        text: &str,
    ) -> Result<ReloadReport, SettingsError> {
        let old_flat = flatten(&self.resolve().unwrap_or_else(|_| self.defaults.clone()));
        let mut candidate = self.clone();
        candidate.set_layer(kind, name, text)?;
        let settings = candidate.resolve()?;
        let new_flat = flatten(&settings);
        let changed_keys = diff_flat(&old_flat, &new_flat);
        *self = candidate;
        Ok(ReloadReport {
            settings,
            changed_keys,
        })
    }

    /// Reads a layer file from disk and atomically reloads it; see
    /// [`SettingsStack::reload_user_text`]. File contents are treated
    /// as untrusted syntax (the JSONC parser has a depth limit and
    /// never panics). Errors name the file path as the layer.
    pub fn reload_file(
        &mut self,
        kind: LayerKind,
        path: &Path,
    ) -> Result<ReloadReport, SettingsError> {
        let name = path.display().to_string();
        let text = std::fs::read_to_string(path).map_err(|e| SettingsError {
            kind: SettingsErrorKind::Io,
            layer: name.clone(),
            path: "$".to_string(),
            span: None,
            message: format!("failed to read settings file `{}`: {e}", path.display()),
        })?;
        self.reload(kind, &name, &text)
    }
}

impl Default for SettingsStack {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_and_validate(
    name: &str,
    text: &str,
    defaults: &Settings,
) -> Result<ParsedLayer, SettingsError> {
    let root = crate::jsonc::parse(text).map_err(|e| SettingsError::parse(name, &e))?;
    let layer = ParsedLayer {
        name: name.to_string(),
        text: text.to_string(),
        root,
    };
    // Validate this layer on its own (over the coded defaults) so its
    // errors surface with its own name/spans even if a higher layer
    // would shadow the offending value.
    let node = prune_nulls(node_from(&layer.name, &layer.root, ""));
    decode_root(&node, defaults)?;
    Ok(layer)
}

// ---- merged tree (provenance-carrying) ------------------------------------

#[derive(Debug, Clone)]
enum MergedValue {
    /// `null`: clears the key during a merge and is pruned before
    /// decoding, so decoders only ever meet it inside arrays.
    Null,
    Bool(bool),
    Number(JsoncNumber),
    Text(String),
    Array(Vec<MergedNode>),
    Object(Vec<MergedMember>),
}

#[derive(Debug, Clone)]
struct MergedMember {
    key: String,
    key_layer: String,
    key_span: Span,
    value: MergedNode,
}

#[derive(Debug, Clone)]
struct MergedNode {
    layer: String,
    span: Span,
    value: MergedValue,
}

impl MergedNode {
    fn kind_name(&self) -> &'static str {
        match &self.value {
            MergedValue::Null => "null",
            MergedValue::Bool(_) => "boolean",
            MergedValue::Number(_) => "number",
            MergedValue::Text(_) => "string",
            MergedValue::Array(_) => "array",
            MergedValue::Object(_) => "object",
        }
    }

    fn type_error(&self, path: &str, expected: &'static str) -> SettingsError {
        SettingsError::new(
            SettingsErrorKind::TypeMismatch {
                expected,
                found: self.kind_name(),
            },
            self.layer.clone(),
            path.to_string(),
            Some(self.span),
            format!("expected {expected}, found {}", self.kind_name()),
        )
    }
}

fn join_path(parent: &str, key: &str) -> String {
    if parent.is_empty() {
        key.to_string()
    } else {
        format!("{parent}.{key}")
    }
}

/// Converts a parsed layer into a merged-tree node, lower-casing the
/// keys one level under `languages` (which are case-insensitive) and
/// deep-merging any duplicates that case-folding creates.
fn node_from(layer: &str, spanned: &Spanned<JsoncValue>, path: &str) -> MergedNode {
    let value = match &spanned.value {
        JsoncValue::Null => MergedValue::Null,
        JsoncValue::Bool(b) => MergedValue::Bool(*b),
        JsoncValue::Number(n) => MergedValue::Number(n.clone()),
        JsoncValue::String(s) => MergedValue::Text(s.clone()),
        JsoncValue::Array(items) => MergedValue::Array(
            items
                .iter()
                .enumerate()
                .map(|(i, item)| node_from(layer, item, &format!("{path}[{i}]")))
                .collect(),
        ),
        JsoncValue::Object(members) => {
            let fold_case = path == "languages";
            let mut merged_members: Vec<MergedMember> = Vec::with_capacity(members.len());
            for (key, value) in members {
                let key_text = if fold_case {
                    key.value.to_lowercase()
                } else {
                    key.value.clone()
                };
                let child_path = join_path(path, &key_text);
                let node = node_from(layer, value, &child_path);
                if fold_case {
                    if let Some(existing) = merged_members
                        .iter_mut()
                        .find(|m: &&mut MergedMember| m.key == key_text)
                    {
                        existing.key_span = key.span;
                        existing.key_layer = layer.to_string();
                        match merge_nodes(existing.value.clone(), node) {
                            Some(merged) => existing.value = merged,
                            None => existing.value = null_node(layer, value.span),
                        }
                        continue;
                    }
                }
                merged_members.push(MergedMember {
                    key: key_text,
                    key_layer: layer.to_string(),
                    key_span: key.span,
                    value: node,
                });
            }
            MergedValue::Object(merged_members)
        }
    };
    MergedNode {
        layer: layer.to_string(),
        span: spanned.span,
        value,
    }
}

fn null_node(layer: &str, span: Span) -> MergedNode {
    MergedNode {
        layer: layer.to_string(),
        span,
        value: MergedValue::Null,
    }
}

/// Deep merge: `overlay` wins, except that a `null` overlay is
/// transparent — it reveals the base value (clearing only this layer's
/// contribution). Objects merge member by member; everything else
/// replaces.
fn merge_nodes(base: MergedNode, overlay: MergedNode) -> Option<MergedNode> {
    if matches!(overlay.value, MergedValue::Null) {
        return Some(base);
    }
    let overlay_layer = overlay.layer.clone();
    let overlay_span = overlay.span;
    match (base.value, overlay.value) {
        (MergedValue::Object(mut result), MergedValue::Object(overlay_members)) => {
            for member in overlay_members {
                if matches!(member.value.value, MergedValue::Null) {
                    // Transparent: keep the base member (if any) untouched.
                    continue;
                }
                match result.iter_mut().find(|m| m.key == member.key) {
                    Some(existing) => {
                        let old_layer = existing.value.layer.clone();
                        let old_span = existing.value.span;
                        existing.key_layer.clone_from(&member.key_layer);
                        existing.key_span = member.key_span;
                        let old = std::mem::replace(
                            &mut existing.value,
                            null_node(&member.key_layer, member.key_span),
                        );
                        // A `null` result is represented by a null node
                        // and dropped by the retain below.
                        existing.value = merge_nodes(old, member.value)
                            .unwrap_or_else(|| null_node(&old_layer, old_span));
                    }
                    None => result.push(member),
                }
            }
            result.retain(|m| !matches!(m.value.value, MergedValue::Null));
            Some(MergedNode {
                layer: overlay_layer,
                span: overlay_span,
                value: MergedValue::Object(result),
            })
        }
        (_, overlay_value) => Some(MergedNode {
            layer: overlay_layer,
            span: overlay_span,
            value: overlay_value,
        }),
    }
}

/// Removes object members whose value is `null` (recursively), which is
/// how a lone layer expresses "fall back to the layer below".
fn prune_nulls(node: MergedNode) -> MergedNode {
    match node.value {
        MergedValue::Object(members) => {
            let members = members
                .into_iter()
                .filter(|m| !matches!(m.value.value, MergedValue::Null))
                .map(|m| MergedMember {
                    value: prune_nulls(m.value),
                    ..m
                })
                .collect();
            MergedNode {
                value: MergedValue::Object(members),
                ..node
            }
        }
        MergedValue::Array(items) => MergedNode {
            value: MergedValue::Array(items.into_iter().map(prune_nulls).collect()),
            ..node
        },
        other => MergedNode {
            value: other,
            ..node
        },
    }
}

// ---- decoding the merged tree into Settings -------------------------------

const TOP_LEVEL_KEYS: &[&str] = &[
    "tab_width",
    "font_size",
    "theme",
    "vim_mode",
    "soft_wrap",
    "formatter",
    "lsp",
    "languages",
];
const LANGUAGE_KEYS: &[&str] = &["tab_width", "formatter", "lsp"];
const LSP_KEYS: &[&str] = &["enabled", "command", "args"];

/// Defence-in-depth for the decode matches below: `check_unknown` has
/// already rejected unknown keys, but if the allow-lists and the match
/// arms ever diverge, user config must surface as an error naming the
/// key — never a panic.
fn unknown_key_error(member: &MergedMember, path: &str) -> SettingsError {
    SettingsError::new(
        SettingsErrorKind::UnknownKey,
        member.key_layer.clone(),
        path.to_string(),
        Some(member.key_span),
        format!("unknown setting `{}`", member.key),
    )
}

fn decode_root(root: &MergedNode, defaults: &Settings) -> Result<Settings, SettingsError> {
    let members = expect_object(root, "$")?;
    check_unknown(members, TOP_LEVEL_KEYS, "")?;
    let mut out = defaults.clone();
    for member in members {
        let path = member.key.as_str();
        match member.key.as_str() {
            "tab_width" => {
                out.tab_width = decode_tab_width(&member.value, path)?;
            }
            "font_size" => {
                out.font_size = decode_font_size(&member.value, path)?;
            }
            "theme" => {
                out.theme = decode_non_empty_string(&member.value, path, "theme")?;
            }
            "vim_mode" => {
                out.vim_mode = decode_bool(&member.value, path)?;
            }
            "soft_wrap" => {
                out.soft_wrap = decode_bool(&member.value, path)?;
            }
            "formatter" => {
                out.formatter = Some(decode_non_empty_string(&member.value, path, "formatter")?);
            }
            "lsp" => {
                out.lsp = Some(decode_lsp_settings(
                    &member.value,
                    path,
                    &out.lsp.clone().unwrap_or_default(),
                )?);
            }
            "languages" => {
                decode_languages(&member.value, path, &mut out)?;
            }
            _ => return Err(unknown_key_error(member, path)),
        }
    }
    Ok(out)
}

fn expect_object<'a>(
    node: &'a MergedNode,
    path: &str,
) -> Result<&'a [MergedMember], SettingsError> {
    match &node.value {
        MergedValue::Object(members) => Ok(members),
        _ => Err(node.type_error(path, "object")),
    }
}

fn check_unknown(
    members: &[MergedMember],
    allowed: &[&str],
    parent_path: &str,
) -> Result<(), SettingsError> {
    for member in members {
        if !allowed.contains(&member.key.as_str()) {
            let path = join_path(parent_path, &member.key);
            let suggestion = suggest(&member.key, allowed);
            let message = match suggestion {
                Some(s) => format!("unknown setting `{}`; did you mean `{s}`?", member.key),
                None => format!("unknown setting `{}`", member.key),
            };
            return Err(SettingsError::new(
                SettingsErrorKind::UnknownKey,
                member.key_layer.clone(),
                path,
                Some(member.key_span),
                message,
            ));
        }
    }
    Ok(())
}

/// Nearest allowed key by Levenshtein distance (≤ 2), for "did you mean".
fn suggest<'a>(key: &str, allowed: &[&'a str]) -> Option<&'a str> {
    let mut best: Option<(&str, usize)> = None;
    for candidate in allowed {
        let distance = levenshtein(key, candidate);
        let qualifies = distance <= 2
            || (key.len() >= 3 && candidate.starts_with(key))
            || (candidate.len() >= 3 && key.starts_with(candidate));
        if qualifies && best.is_none_or(|(_, d)| distance < d) {
            best = Some((candidate, distance));
        }
    }
    best.map(|(candidate, _)| candidate)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn decode_bool(node: &MergedNode, path: &str) -> Result<bool, SettingsError> {
    match &node.value {
        MergedValue::Bool(b) => Ok(*b),
        _ => Err(node.type_error(path, "boolean")),
    }
}

fn decode_non_empty_string(
    node: &MergedNode,
    path: &str,
    what: &str,
) -> Result<String, SettingsError> {
    match &node.value {
        MergedValue::Text(s) if s.is_empty() => Err(SettingsError::new(
            SettingsErrorKind::InvalidValue,
            node.layer.clone(),
            path.to_string(),
            Some(node.span),
            format!("{what} must not be empty"),
        )),
        MergedValue::Text(s) => Ok(s.clone()),
        _ => Err(node.type_error(path, "string")),
    }
}

fn decode_number<'a>(node: &'a MergedNode, path: &str) -> Result<&'a JsoncNumber, SettingsError> {
    match &node.value {
        MergedValue::Number(n) => Ok(n),
        _ => Err(node.type_error(path, "number")),
    }
}

fn decode_tab_width(node: &MergedNode, path: &str) -> Result<u32, SettingsError> {
    let number = decode_number(node, path)?;
    match number.as_i64() {
        Some(v) if (MIN_TAB_WIDTH as i64..=MAX_TAB_WIDTH as i64).contains(&v) => Ok(v as u32),
        Some(v) => Err(SettingsError::new(
            SettingsErrorKind::InvalidValue,
            node.layer.clone(),
            path.to_string(),
            Some(node.span),
            format!("tab_width must be between {MIN_TAB_WIDTH} and {MAX_TAB_WIDTH}, found {v}"),
        )),
        None => Err(SettingsError::new(
            SettingsErrorKind::InvalidValue,
            node.layer.clone(),
            path.to_string(),
            Some(node.span),
            format!("tab_width must be an integer, found {}", number.raw()),
        )),
    }
}

fn decode_font_size(node: &MergedNode, path: &str) -> Result<f32, SettingsError> {
    let number = decode_number(node, path)?;
    #[allow(clippy::cast_possible_truncation)]
    let value = number.as_f64() as f32;
    if value.is_finite() && (MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&value) {
        Ok(value)
    } else {
        Err(SettingsError::new(
            SettingsErrorKind::InvalidValue,
            node.layer.clone(),
            path.to_string(),
            Some(node.span),
            format!(
                "font_size must be between {MIN_FONT_SIZE} and {MAX_FONT_SIZE}, found {}",
                number.raw()
            ),
        ))
    }
}

fn decode_string_list(node: &MergedNode, path: &str) -> Result<Vec<String>, SettingsError> {
    match &node.value {
        MergedValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                let item_path = format!("{path}[{i}]");
                match &item.value {
                    MergedValue::Text(s) => out.push(s.clone()),
                    _ => return Err(item.type_error(&item_path, "string")),
                }
            }
            Ok(out)
        }
        _ => Err(node.type_error(path, "array of strings")),
    }
}

fn decode_lsp_settings(
    node: &MergedNode,
    path: &str,
    base: &LspSettings,
) -> Result<LspSettings, SettingsError> {
    let members = expect_object(node, path)?;
    check_unknown(members, LSP_KEYS, path)?;
    let mut out = base.clone();
    for member in members {
        let member_path = join_path(path, &member.key);
        match member.key.as_str() {
            "enabled" => out.enabled = decode_bool(&member.value, &member_path)?,
            "command" => {
                out.command = Some(decode_non_empty_string(
                    &member.value,
                    &member_path,
                    "lsp.command",
                )?);
            }
            "args" => out.args = decode_string_list(&member.value, &member_path)?,
            _ => return Err(unknown_key_error(member, &member_path)),
        }
    }
    Ok(out)
}

fn decode_lsp_override(node: &MergedNode, path: &str) -> Result<LspOverride, SettingsError> {
    let members = expect_object(node, path)?;
    check_unknown(members, LSP_KEYS, path)?;
    let mut out = LspOverride::default();
    for member in members {
        let member_path = join_path(path, &member.key);
        match member.key.as_str() {
            "enabled" => out.enabled = Some(decode_bool(&member.value, &member_path)?),
            "command" => {
                out.command = Some(decode_non_empty_string(
                    &member.value,
                    &member_path,
                    "lsp.command",
                )?);
            }
            "args" => {
                out.args = Some(decode_string_list(&member.value, &member_path)?);
            }
            _ => return Err(unknown_key_error(member, &member_path)),
        }
    }
    Ok(out)
}

fn decode_languages(
    node: &MergedNode,
    path: &str,
    out: &mut Settings,
) -> Result<(), SettingsError> {
    let members = expect_object(node, path)?;
    for member in members {
        let name = member.key.clone();
        if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(SettingsError::new(
                SettingsErrorKind::InvalidValue,
                member.key_layer.clone(),
                path.to_string(),
                Some(member.key_span),
                format!(
                    "invalid language name `{name}`: names must be non-empty and contain no whitespace"
                ),
            ));
        }
        let lang_path = join_path(path, &name);
        let lang_members = expect_object(&member.value, &lang_path)?;
        check_unknown(lang_members, LANGUAGE_KEYS, &lang_path)?;
        // Start from any coded-default override for this language.
        let mut language = out.languages.entry(name).or_default().clone();
        for lm in lang_members {
            let member_path = join_path(&lang_path, &lm.key);
            match lm.key.as_str() {
                "tab_width" => {
                    language.tab_width = Some(decode_tab_width(&lm.value, &member_path)?)
                }
                "formatter" => {
                    language.formatter = Some(decode_non_empty_string(
                        &lm.value,
                        &member_path,
                        "formatter",
                    )?);
                }
                "lsp" => {
                    language.lsp = Some(decode_lsp_override(&lm.value, &member_path)?);
                }
                _ => return Err(unknown_key_error(lm, &member_path)),
            }
        }
        out.languages.insert(member.key.clone(), language);
    }
    Ok(())
}

// ---- live-reload diffing ---------------------------------------------------

/// Flattens effective settings to dotted-path → rendered value.
/// Optional fields appear only when set, so gaining/losing them shows
/// up as a key appearing/disappearing in the diff.
fn flatten(settings: &Settings) -> BTreeMap<String, String> {
    let mut flat = BTreeMap::new();
    flat.insert("tab_width".into(), settings.tab_width.to_string());
    flat.insert("font_size".into(), settings.font_size.to_string());
    flat.insert("theme".into(), settings.theme.clone());
    flat.insert("vim_mode".into(), settings.vim_mode.to_string());
    flat.insert("soft_wrap".into(), settings.soft_wrap.to_string());
    if let Some(formatter) = &settings.formatter {
        flat.insert("formatter".into(), formatter.clone());
    }
    if let Some(lsp) = &settings.lsp {
        flat.insert("lsp.enabled".into(), lsp.enabled.to_string());
        if let Some(command) = &lsp.command {
            flat.insert("lsp.command".into(), command.clone());
        }
        flat.insert("lsp.args".into(), format!("{:?}", lsp.args));
    }
    for (name, language) in &settings.languages {
        let base = format!("languages.{name}");
        if let Some(tab_width) = language.tab_width {
            flat.insert(format!("{base}.tab_width"), tab_width.to_string());
        }
        if let Some(formatter) = &language.formatter {
            flat.insert(format!("{base}.formatter"), formatter.clone());
        }
        if let Some(lsp) = &language.lsp {
            if let Some(enabled) = lsp.enabled {
                flat.insert(format!("{base}.lsp.enabled"), enabled.to_string());
            }
            if let Some(command) = &lsp.command {
                flat.insert(format!("{base}.lsp.command"), command.clone());
            }
            if let Some(args) = &lsp.args {
                flat.insert(format!("{base}.lsp.args"), format!("{args:?}"));
            }
        }
    }
    flat
}

fn diff_flat(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) -> Vec<String> {
    let mut keys: Vec<&String> = old.keys().chain(new.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|k| old.get(*k) != new.get(*k))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack_with(user: &str, project: &str) -> SettingsStack {
        let mut stack = SettingsStack::new();
        stack.set_user_text(user).unwrap();
        stack.set_project_text(project).unwrap();
        stack
    }

    #[test]
    fn defaults_only() {
        let s = SettingsStack::new().resolve().unwrap();
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn merge_order_defaults_user_project() {
        let stack = stack_with(
            "{ \"tab_width\": 2, \"font_size\": 16, \"vim_mode\": true }",
            "{ \"tab_width\": 8 }",
        );
        let s = stack.resolve().unwrap();
        assert_eq!(s.tab_width, 8, "project beats user");
        assert_eq!(s.font_size, 16.0, "user beats default");
        assert!(s.vim_mode);
        assert_eq!(s.theme, "Kestrel Night", "untouched default survives");
    }

    #[test]
    fn deep_merge_of_language_objects() {
        let stack = stack_with(
            "{ \"languages\": { \"rust\": { \"tab_width\": 2 } } }",
            "{ \"languages\": { \"rust\": { \"formatter\": \"rustfmt\" } } }",
        );
        let eff = stack.effective_for_language("rust").unwrap();
        assert_eq!(eff.tab_width, 2, "user language key survives project merge");
        assert_eq!(eff.formatter.as_deref(), Some("rustfmt"));
        // Other languages fall back to top level.
        assert_eq!(stack.effective_for_language("swift").unwrap().tab_width, 4);
    }

    #[test]
    fn project_language_key_wins_over_user() {
        let stack = stack_with(
            "{ \"languages\": { \"rust\": { \"tab_width\": 2 } } }",
            "{ \"languages\": { \"rust\": { \"tab_width\": 8 } } }",
        );
        assert_eq!(stack.effective_for_language("rust").unwrap().tab_width, 8);
    }

    #[test]
    fn language_names_are_case_insensitive_across_layers() {
        let stack = stack_with(
            "{ \"languages\": { \"Rust\": { \"tab_width\": 2 } } }",
            "{ \"languages\": { \"RUST\": { \"formatter\": \"rustfmt\" } } }",
        );
        let s = stack.resolve().unwrap();
        assert_eq!(s.languages.len(), 1);
        assert!(s.languages.contains_key("rust"));
        let eff = s.for_language("RuSt");
        assert_eq!(eff.tab_width, 2);
        assert_eq!(eff.formatter.as_deref(), Some("rustfmt"));
    }

    #[test]
    fn null_clears_back_to_lower_layer() {
        let stack = stack_with(
            "{ \"vim_mode\": true, \"tab_width\": 2 }",
            "{ \"vim_mode\": null, \"tab_width\": null }",
        );
        let s = stack.resolve().unwrap();
        assert!(s.vim_mode, "project null clears to user true");
        assert_eq!(s.tab_width, 2);
        // …and with no lower layer, null clears to the coded default.
        let mut stack = SettingsStack::new();
        stack.set_user_text("{ \"vim_mode\": null }").unwrap();
        assert!(!stack.resolve().unwrap().vim_mode);
    }

    #[test]
    fn arrays_replace_not_concatenate() {
        let stack = stack_with(
            "{ \"lsp\": { \"command\": \"clangd\", \"args\": [\"--a\", \"--b\"] } }",
            "{ \"lsp\": { \"args\": [\"--c\"] } }",
        );
        let eff = stack.effective_for_language("c").unwrap();
        assert_eq!(eff.lsp_args, ["--c"]);
        assert_eq!(
            eff.lsp_command.as_deref(),
            Some("clangd"),
            "sibling key deep-merges"
        );
    }

    #[test]
    fn per_language_lsp_override_resolves() {
        let stack = stack_with(
            "{ \"lsp\": { \"command\": \"sourcekit-lsp\" },
               \"languages\": { \"swift\": { \"lsp\": { \"enabled\": false } } } }",
            "{}",
        );
        let swift = stack.effective_for_language("swift").unwrap();
        assert!(!swift.lsp_enabled);
        assert_eq!(swift.lsp_command.as_deref(), Some("sourcekit-lsp"));
        let rust = stack.effective_for_language("rust").unwrap();
        assert!(rust.lsp_enabled);
    }

    #[test]
    fn unknown_top_level_key_error_is_precise() {
        let src = "{\n  \"tab_widt\": 2\n}";
        let mut stack = SettingsStack::new();
        let err = stack.set_user_text(src).unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::UnknownKey);
        assert_eq!(err.layer, "user");
        assert_eq!(err.path, "tab_widt");
        assert_eq!((err.line(), err.column()), (Some(2), Some(3)));
        let span = err.span.unwrap();
        assert_eq!(&src[span.start_offset..span.end_offset], "\"tab_widt\"");
        assert!(
            err.message.contains("did you mean `tab_width`"),
            "{}",
            err.message
        );
        assert!(
            err.to_string()
                .contains("user: tab_widt at line 2 column 3"),
            "{err}"
        );
        // Failed load leaves the stack untouched.
        assert_eq!(stack.user_text(), None);
    }

    #[test]
    fn unknown_nested_key_error_is_precise() {
        let src = "// prefs\n{\n  \"languages\": {\n    \"rust\": { \"tab_widt\": 4 }\n  }\n}";
        let mut stack = SettingsStack::new();
        let err = stack.set_project_text(src).unwrap_err();
        assert_eq!(err.layer, "project");
        assert_eq!(err.path, "languages.rust.tab_widt");
        assert_eq!(err.line(), Some(4));
        let span = err.span.unwrap();
        assert_eq!(&src[span.start_offset..span.end_offset], "\"tab_widt\"");
    }

    #[test]
    fn unknown_lsp_key_error() {
        let mut stack = SettingsStack::new();
        let err = stack
            .set_user_text("{ \"lsp\": { \"enable\": true } }")
            .unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::UnknownKey);
        assert_eq!(err.path, "lsp.enable");
        assert!(err.message.contains("`enabled`"), "{}", err.message);
    }

    #[test]
    fn type_errors_point_at_the_value() {
        let mut stack = SettingsStack::new();
        let src = "{\n  \"tab_width\": \"four\"\n}";
        let err = stack.set_user_text(src).unwrap_err();
        assert_eq!(
            err.kind,
            SettingsErrorKind::TypeMismatch {
                expected: "number",
                found: "string"
            }
        );
        assert_eq!(err.path, "tab_width");
        assert_eq!(err.line(), Some(2));
        let span = err.span.unwrap();
        assert_eq!(&src[span.start_offset..span.end_offset], "\"four\"");
    }

    #[test]
    fn type_errors_at_every_level() {
        for (src, path) in [
            ("{ \"vim_mode\": \"yes\" }", "vim_mode"),
            ("{ \"languages\": [] }", "languages"),
            ("{ \"languages\": { \"rust\": 3 } }", "languages.rust"),
            (
                "{ \"languages\": { \"rust\": { \"formatter\": 9 } } }",
                "languages.rust.formatter",
            ),
            ("{ \"lsp\": { \"args\": \"--stdio\" } }", "lsp.args"),
            ("{ \"lsp\": { \"args\": [\"ok\", 5] } }", "lsp.args[1]"),
            ("{ \"lsp\": true }", "lsp"),
            ("[1, 2]", "$"),
            ("\"hello\"", "$"),
        ] {
            let mut stack = SettingsStack::new();
            let err = stack.set_user_text(src).unwrap_err();
            assert_eq!(err.path, path, "src: {src}");
            assert!(
                matches!(err.kind, SettingsErrorKind::TypeMismatch { .. }),
                "src: {src}, err: {err}"
            );
        }
    }

    #[test]
    fn range_and_value_errors() {
        for (src, fragment) in [
            ("{ \"tab_width\": 0 }", "between 1 and 32"),
            ("{ \"tab_width\": 33 }", "between 1 and 32"),
            ("{ \"tab_width\": -2 }", "between 1 and 32"),
            ("{ \"tab_width\": 2.5 }", "must be an integer"),
            ("{ \"font_size\": 0 }", "font_size must be between"),
            ("{ \"font_size\": 1000 }", "font_size must be between"),
            ("{ \"theme\": \"\" }", "must not be empty"),
            ("{ \"formatter\": \"\" }", "must not be empty"),
            (
                "{ \"languages\": { \"\": { \"tab_width\": 2 } } }",
                "invalid language name",
            ),
            (
                "{ \"languages\": { \"rust lang\": {} } }",
                "invalid language name",
            ),
        ] {
            let mut stack = SettingsStack::new();
            let err = stack.set_user_text(src).unwrap_err();
            assert_eq!(err.kind, SettingsErrorKind::InvalidValue, "src: {src}");
            assert!(err.message.contains(fragment), "src: {src}, err: {err}");
            assert!(err.span.is_some(), "src: {src}");
        }
    }

    #[test]
    fn boundary_values_are_accepted() {
        let mut stack = SettingsStack::new();
        stack
            .set_user_text("{ \"tab_width\": 1, \"font_size\": 4.0, \"languages\": { \"C++\": { \"tab_width\": 32 } } }")
            .unwrap();
        let s = stack.resolve().unwrap();
        assert_eq!(s.tab_width, 1);
        assert_eq!(s.for_language("c++").tab_width, 32);
        // Integral floats are accepted for integer settings.
        let mut stack = SettingsStack::new();
        stack.set_user_text("{ \"tab_width\": 2.0 }").unwrap();
        assert_eq!(stack.resolve().unwrap().tab_width, 2);
    }

    #[test]
    fn shadowed_bad_values_still_error_in_their_own_layer() {
        // Project would fix tab_width, but the user file is still wrong
        // and must say so, pointing at the user layer.
        let mut stack = SettingsStack::new();
        let err = stack
            .set_user_text("{ \"tab_width\": \"four\" }")
            .unwrap_err();
        assert_eq!(err.layer, "user");
        assert_eq!(err.path, "tab_width");
    }

    #[test]
    fn parse_errors_carry_layer_and_location() {
        let mut stack = SettingsStack::new();
        let err = stack
            .set_project_text("{\n  \"tab_width\": 2,\n  \"tab_width\": 4\n}")
            .unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::Parse);
        assert_eq!(err.layer, "project");
        assert_eq!(err.line(), Some(3));
        assert!(err.message.contains("duplicate key"), "{}", err.message);

        let err = stack.set_user_text("{ /* unterminated").unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::Parse);
        assert_eq!(err.layer, "user");
    }

    #[test]
    fn live_reload_reports_changed_keys() {
        let mut stack = SettingsStack::new();
        stack.set_user_text("{ \"tab_width\": 2 }").unwrap();
        let report = stack
            .reload_user_text(
                "{ \"tab_width\": 8, \"languages\": { \"rust\": { \"tab_width\": 4 } } }",
            )
            .unwrap();
        assert_eq!(report.settings.tab_width, 8);
        assert_eq!(
            report.changed_keys,
            ["languages.rust.tab_width", "tab_width"]
        );
        // Reloading identical text changes nothing.
        let report2 = stack
            .reload_user_text(
                "{ \"tab_width\": 8, \"languages\": { \"rust\": { \"tab_width\": 4 } } }",
            )
            .unwrap();
        assert!(report2.changed_keys.is_empty());
    }

    #[test]
    fn failed_reload_is_atomic() {
        let mut stack = SettingsStack::new();
        stack.set_user_text("{ \"tab_width\": 2 }").unwrap();
        let before = stack.resolve().unwrap();
        let err = stack
            .reload_user_text("{ \"tab_width\": \"four\" }")
            .unwrap_err();
        assert_eq!(err.path, "tab_width");
        assert_eq!(
            stack.resolve().unwrap(),
            before,
            "old layer survives bad reload"
        );
        assert_eq!(stack.user_text(), Some("{ \"tab_width\": 2 }"));
        // And a later good reload still works.
        assert!(stack.reload_user_text("{ \"tab_width\": 3 }").is_ok());
        assert_eq!(stack.resolve().unwrap().tab_width, 3);
    }

    #[test]
    fn replacing_a_layer_with_empty_object_resets_to_defaults() {
        let mut stack = SettingsStack::new();
        stack.set_user_text("{ \"tab_width\": 2 }").unwrap();
        stack.set_user_text("{}").unwrap();
        assert_eq!(stack.resolve().unwrap().tab_width, 4);
    }

    #[test]
    fn custom_defaults_form_the_bottom_layer() {
        let defaults = Settings {
            tab_width: 3,
            ..Default::default()
        };
        let mut stack = SettingsStack::with_defaults(defaults);
        assert_eq!(stack.resolve().unwrap().tab_width, 3);
        stack.set_project_text("{ \"tab_width\": null }").unwrap();
        assert_eq!(stack.resolve().unwrap().tab_width, 3);
    }

    #[test]
    fn reload_file_round_trip_and_missing_file() {
        let dir =
            std::env::temp_dir().join(format!("kestrel-settings-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.jsonc");
        std::fs::write(&path, "// mine\n{ \"tab_width\": 7, }").unwrap();
        let mut stack = SettingsStack::new();
        let report = stack.reload_file(LayerKind::User, &path).unwrap();
        assert_eq!(report.settings.tab_width, 7);
        // Missing file: Io error naming the path, layer untouched.
        let missing = dir.join("nope.jsonc");
        let err = stack.reload_file(LayerKind::User, &missing).unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::Io);
        assert!(err.message.contains("nope.jsonc"), "{}", err.message);
        assert_eq!(stack.resolve().unwrap().tab_width, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn layer_kind_names_and_error_without_span_display() {
        assert_eq!(LayerKind::User.name(), "user");
        assert_eq!(LayerKind::Project.name(), "project");

        let err = SettingsError {
            kind: SettingsErrorKind::Io,
            layer: "user".to_string(),
            path: "$".to_string(),
            span: None,
            message: "failed to read".to_string(),
        };
        assert_eq!(err.line(), None);
        assert_eq!(err.column(), None);
        assert_eq!(err.to_string(), "user: $: failed to read");
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn stack_accessors_reflect_loaded_layers_and_failed_set_preserves() {
        let defaults = Settings {
            tab_width: 3,
            ..Default::default()
        };
        let mut stack = SettingsStack::with_defaults(defaults.clone());
        assert_eq!(stack.defaults(), &defaults);
        assert_eq!(stack.user_text(), None);
        assert_eq!(stack.project_text(), None);
        assert_eq!(
            SettingsStack::default().resolve().unwrap(),
            Settings::default()
        );

        stack.set_user_text("{ \"tab_width\": 2 }").unwrap();
        stack.set_project_text("{ \"tab_width\": 8 }").unwrap();
        assert_eq!(stack.user_text(), Some("{ \"tab_width\": 2 }"));
        assert_eq!(stack.project_text(), Some("{ \"tab_width\": 8 }"));

        // A failing set_user_text keeps the previous user layer text.
        assert!(stack.set_user_text("{ \"tab_width\": \"four\" }").is_err());
        assert_eq!(stack.user_text(), Some("{ \"tab_width\": 2 }"));
        assert_eq!(stack.resolve().unwrap().tab_width, 8);
    }

    #[test]
    fn case_folded_duplicate_languages_merge_within_one_layer() {
        let mut stack = SettingsStack::new();
        stack
            .set_user_text(
                "{ \"languages\": { \"Rust\": { \"tab_width\": 2 }, \"RUST\": { \"formatter\": \"rustfmt\" } } }",
            )
            .unwrap();
        let s = stack.resolve().unwrap();
        assert_eq!(s.languages.len(), 1, "Rust/RUST are one language: {s:?}");
        let eff = s.for_language("rust");
        assert_eq!(eff.tab_width, 2);
        assert_eq!(eff.formatter.as_deref(), Some("rustfmt"));
    }

    #[test]
    fn unknown_key_suggestions_cover_prefix_and_no_match() {
        let mut stack = SettingsStack::new();
        // A proper prefix suggests the full key even beyond edit distance 2.
        let err = stack.set_user_text("{ \"tab\": 2 }").unwrap_err();
        assert!(err.message.contains("did you mean `tab_width`"), "{}", err.message);
        // A key nowhere near any allowed name gets no suggestion.
        let err = stack.set_user_text("{ \"zzzzzz\": 2 }").unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::UnknownKey);
        assert!(!err.message.contains("did you mean"), "{}", err.message);
        // Unknown keys under a per-language lsp override name the full path.
        let err = stack
            .set_user_text("{ \"languages\": { \"rust\": { \"lsp\": { \"enable\": true } } } }")
            .unwrap_err();
        assert_eq!(err.path, "languages.rust.lsp.enable");
    }

    #[test]
    fn reload_reports_removed_optional_keys_and_nested_changes() {
        let mut stack = SettingsStack::new();
        stack
            .set_user_text(
                "{ \"formatter\": \"rustfmt\", \"lsp\": { \"command\": \"clangd\", \"args\": [\"--a\"] }, \"languages\": { \"rust\": { \"lsp\": { \"enabled\": false } } } }",
            )
            .unwrap();
        let report = stack.reload_user_text("{}").unwrap();
        assert_eq!(report.settings.formatter, None);
        assert_eq!(report.settings.lsp, None);
        assert!(report.settings.languages.is_empty());
        for key in [
            "formatter",
            "lsp.args",
            "lsp.command",
            "lsp.enabled",
            "languages.rust.lsp.enabled",
        ] {
            assert!(report.changed_keys.contains(&key.to_string()), "{key} in {:?}", report.changed_keys);
        }

        // Changing only lsp.args reports just that leaf.
        stack.reload_user_text("{ \"lsp\": { \"args\": [\"--a\"] } }").unwrap();
        let report = stack.reload_user_text("{ \"lsp\": { \"args\": [\"--b\"] } }").unwrap();
        assert_eq!(report.changed_keys, ["lsp.args"]);
    }

    #[test]
    fn null_object_member_reveals_the_layer_below() {
        // A null member clears only its own layer's contribution: the
        // user value below the project null reappears (same rule the
        // scalar tests pin, exercised here for whole objects).
        let stack = stack_with(
            "{ \"lsp\": { \"command\": \"clangd\" }, \"languages\": { \"rust\": { \"tab_width\": 2 } } }",
            "{ \"lsp\": null, \"languages\": null }",
        );
        let s = stack.resolve().unwrap();
        assert_eq!(
            s.lsp,
            Some(LspSettings {
                enabled: true,
                command: Some("clangd".to_string()),
                args: Vec::new(),
            })
        );
        assert_eq!(s.for_language("rust").tab_width, 2);
        assert_eq!(s.tab_width, Settings::default().tab_width);
    }

    #[test]
    fn reload_file_invalid_content_names_the_path_and_preserves_layer() {
        let dir = std::env::temp_dir().join(format!(
            "kestrel-settings-reload-bad-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.jsonc");
        std::fs::write(&path, "{ \"tab_width\": \"four\" }").unwrap();

        let mut stack = SettingsStack::new();
        stack.set_user_text("{ \"tab_width\": 2 }").unwrap();
        let err = stack.reload_file(LayerKind::User, &path).unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::TypeMismatch {
            expected: "number",
            found: "string",
        });
        assert_eq!(err.layer, path.display().to_string());
        assert_eq!(err.path, "tab_width");
        assert_eq!(stack.resolve().unwrap().tab_width, 2, "old layer survives");

        // A directory cannot be read as a settings file: Io, layer intact.
        let err = stack.reload_file(LayerKind::Project, &dir).unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::Io);
        assert_eq!(err.layer, dir.display().to_string());
        assert_eq!(err.line(), None);
        assert_eq!(stack.resolve().unwrap().tab_width, 2);
        assert_eq!(stack.project_text(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_numeric_boundaries_and_exponent_forms() {
        let mut stack = SettingsStack::new();
        stack
            .set_user_text("{ \"font_size\": 144.0, \"tab_width\": 2e1 }")
            .unwrap();
        let s = stack.resolve().unwrap();
        assert_eq!(s.font_size, 144.0);
        assert_eq!(s.tab_width, 20, "exponent form is integral");

        let mut stack = SettingsStack::new();
        let err = stack.set_user_text("{ \"font_size\": 144.5 }").unwrap_err();
        assert_eq!(err.kind, SettingsErrorKind::InvalidValue);
        assert_eq!(err.path, "font_size");
        // A null inside an args array is a type error at the element path.
        let err = stack
            .set_user_text("{ \"lsp\": { \"args\": [\"ok\", null] } }")
            .unwrap_err();
        assert_eq!(err.path, "lsp.args[1]");
        assert!(matches!(
            err.kind,
            SettingsErrorKind::TypeMismatch { expected: "string", found: "null" }
        ));
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Precedence: whichever of defaults/user/project is the highest
        /// layer that sets tab_width wins.
        #[test]
        fn tab_width_precedence(
            default_tab in 1..=32u32,
            user_tab in 1..=32u32,
            project_tab in 1..=32u32,
            has_user in any::<bool>(),
            has_project in any::<bool>(),
        ) {
            let defaults = Settings {
                tab_width: default_tab,
                ..Default::default()
            };
            let mut stack = SettingsStack::with_defaults(defaults);
            if has_user {
                stack.set_user_text(&format!("{{ \"tab_width\": {user_tab} }}")).unwrap();
            }
            if has_project {
                stack.set_project_text(&format!("{{ \"tab_width\": {project_tab} }}")).unwrap();
            }
            let expected = if has_project {
                project_tab
            } else if has_user {
                user_tab
            } else {
                default_tab
            };
            prop_assert_eq!(stack.resolve().unwrap().tab_width, expected);
        }

        /// Deep merge: sibling keys set by different layers coexist.
        #[test]
        fn language_deep_merge_holds(
            user_tab in 1..=32u32,
            tag in 0..1000u32,
        ) {
            let mut stack = SettingsStack::new();
            stack.set_user_text(&format!(
                "{{ \"languages\": {{ \"rust\": {{ \"tab_width\": {user_tab} }} }} }}"
            )).unwrap();
            let formatter = format!("fmt-{tag}");
            stack.set_project_text(&format!(
                "{{ \"languages\": {{ \"rust\": {{ \"formatter\": \"{formatter}\" }} }} }}"
            )).unwrap();
            let eff = stack.effective_for_language("rust").unwrap();
            prop_assert_eq!(eff.tab_width, user_tab);
            prop_assert_eq!(eff.formatter.as_deref(), Some(formatter.as_str()));
        }

        /// Arbitrary text fed through load + reload + resolve never panics.
        #[test]
        fn arbitrary_layer_text_never_panics(
            text in prop::collection::vec(any::<char>(), 0..160)
                .prop_map(|chars| chars.into_iter().collect::<String>())
        ) {
            let mut stack = SettingsStack::new();
            let _ = stack.set_user_text(&text);
            let _ = stack.set_project_text(&text);
            let _ = stack.resolve();
            let _ = stack.reload_user_text(&text);
            let _ = stack.resolve();
        }
    }
}
