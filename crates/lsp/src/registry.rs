//! Language-server registry: how to launch and configure the right
//! server per language on a remote host.
//!
//! Kestrel never spawns language servers on the iPad; they run on the
//! remote host behind `kestrel-remote`. This module is the single place
//! that knows, per launch language ([`Language`]):
//!
//! * which executable(s) to run — preferred candidate first, with
//!   fallbacks (e.g. `basedpyright-langserver`, then
//!   `pyright-langserver`);
//! * the default arguments each server needs (notably `--stdio`);
//! * which project-root markers identify the workspace root;
//! * the `initializationOptions` to send at `initialize` time;
//! * the `workspace/configuration` section the server's settings live
//!   under, so [`crate::workspace_configuration_response`] can resolve
//!   them from `kestrel-settings`.
//!
//! [`ServerRegistry::builtin`] covers all launch languages
//! (TypeScript including its `Tsx` variant, which `kestrel-syntax`
//! models as a separate [`Language`], plus Java for Gradle projects).
//! Blood
//! is the reserved TBD slot: its compiler is not public yet, so its
//! definition is [`ServerAvailability::AwaitingUpstream`] and building a
//! launch plan for it returns `None`.
//!
//! Settings come from `kestrel-settings`: callers pass
//! `Settings::for_language(..)` (or `None` for defaults) to
//! [`ServerDefinition::build_launch`]. A configured command replaces
//! the candidates and takes the configured arguments verbatim; with no
//! command override the default arguments run first and configured
//! extra arguments are appended. `enabled: false` yields no launch
//! plan at all.
//!
//! Root detection ([`find_root`]) walks from the file's directory
//! towards the filesystem root and returns the nearest directory
//! containing a language marker file; failing that, the nearest
//! `.git` ancestor; failing that, the starting directory itself
//! (single-file mode). The existence probe is injected so the same
//! walk works against the local filesystem today and the remote
//! host's filesystem later. Definitions may also carry a strong
//! marker tier ([`ServerDefinition::strong_root_markers`], Java's
//! Gradle `settings` files) that is searched over the whole chain
//! first, so a far strong marker beats a nearer weak one
//! (issue #256); see [`ServerDefinition::detect_root`].
//!
//! Server health is modelled by [`ServerHealthTracker`]: an
//! intentional exit stops the server, a crash schedules a restart
//! with exponential backoff, and after [`RestartPolicy::max_restarts`]
//! crashes inside the policy window the tracker gives up instead of
//! crash-looping a remote process. A run that stayed up for at least
//! [`RestartPolicy::stable_after`] earns a fresh restart budget.
//!
//! ```
//! use std::path::Path;
//!
//! use kestrel_lsp::registry::ServerRegistry;
//! use kestrel_settings::Settings;
//! use kestrel_syntax::Language;
//!
//! let registry = ServerRegistry::builtin();
//! let definition = registry.for_language(Language::Rust).unwrap();
//! assert_eq!(definition.command_candidates, ["rust-analyzer"]);
//!
//! // Settings flow through per language; nothing is configured here.
//! let settings = Settings::default();
//! let plan = definition
//!     .build_launch(Some(&settings.for_language("rust")), Some(Path::new("/ws")))
//!     .unwrap();
//! assert_eq!(plan.command, "rust-analyzer");
//! assert_eq!(plan.root_path.as_deref(), Some(Path::new("/ws")));
//! ```

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use kestrel_settings::EffectiveLanguageSettings;
use kestrel_syntax::Language;
use lsp_types::{ClientCapabilities, ClientInfo, InitializeParams, Uri, WorkspaceFolder};
use serde_json::{json, Value};

/// Marker checked when no language marker matches: the nearest version
/// -control root is the best available workspace-root guess.
const VCS_MARKER: &str = ".git";

/// Line prefix the host probe script prints for each candidate
/// executable it finds (issue #300); see
/// [`ServerDefinition::probe_exec`].
pub const PROBE_OUTPUT_PREFIX: &str = "available:";

/// Shell script the host probe runs under `sh -c` (issue #300).
/// Candidates arrive as `"$@"` (argv after the `sh` script name),
/// never interpolated into this text. The `if` compound exits 0
/// whether or not a candidate was found, so the script's exit
/// status is always 0 when it completes — availability travels
/// only in the `available:<candidate>` stdout lines.
const PROBE_SCRIPT: &str =
    "for c in \"$@\"; do if command -v \"$c\" >/dev/null 2>&1; then printf 'available:%s\\n' \"$c\"; fi; done";

/// Root markers shared by C and C++ (both are served by `clangd`).
const CLANGD_ROOT_MARKERS: &[&str] = &[
    "compile_commands.json",
    "CMakeLists.txt",
    "Makefile",
    "meson.build",
];

/// Whether a language server exists yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServerAvailability {
    /// A server is defined and can be launched.
    Ready,
    /// No upstream server exists yet (the Blood TBD slot).
    AwaitingUpstream,
}

/// How to launch and configure the language server for one language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerDefinition {
    /// Stable identifier, e.g. `"rust-analyzer"` or `"clangd"`. C and
    /// C++ intentionally share the `"clangd"` id.
    pub id: &'static str,
    /// The launch language this definition serves.
    pub language: Language,
    /// LSP `languageId`s for documents of this language, in preference
    /// order. TypeScript lists `"typescriptreact"` second; `.tsx`
    /// files resolve to it via [`ServerDefinition::language_id_for_path`].
    pub language_ids: &'static [&'static str],
    /// Executables to try, preferred first. Empty only for
    /// [`ServerAvailability::AwaitingUpstream`] definitions.
    pub command_candidates: &'static [&'static str],
    /// Arguments passed when no command is configured in settings.
    pub default_args: &'static [&'static str],
    /// File or directory names that mark a workspace root for this
    /// language (searched nearest-first, see [`find_root`]).
    pub root_markers: &'static [&'static str],
    /// Preferred root markers: searched over the whole ancestor
    /// chain before [`root_markers`](Self::root_markers), so a strong
    /// marker far above beats a weak one nearer the file. Gradle is
    /// the motivating case — a subproject's `build.gradle.kts` must
    /// not shadow the root `settings.gradle.kts`, because the
    /// settings file is what defines the build jdtls should import
    /// (issue #256). Empty for every other language.
    pub strong_root_markers: &'static [&'static str],
    /// Relative workspace-storage suffix appended as `-data
    /// <root>/<suffix>` on the default-command launch path (jdtls
    /// only, see the Java definition). Empty means the server picks
    /// its own storage (or needs none). The suffix rides under the
    /// project root on purpose: it stays inside the daemon's `--root`
    /// containment boundary and, for jdtls, under the already
    /// default-ignored `.gradle/` tree (issue #257).
    pub workspace_data_suffix: &'static str,
    /// JSON text for `initializationOptions`; empty means `null`.
    pub initialization_options_json: &'static str,
    /// Top-level key under which this server's
    /// `workspace/configuration` settings live in the document handed
    /// to [`crate::workspace_configuration_response`].
    pub configuration_section: &'static str,
    /// JSON object text seeding this server's configuration section
    /// (its inner keys, without the section wrapper); empty means
    /// no defaults. `extra` values merge over these key by key —
    /// see [`ServerDefinition::configuration`].
    pub default_configuration_json: &'static str,
    /// Whether a server exists for this language yet.
    pub availability: ServerAvailability,
}

impl ServerDefinition {
    /// Whether a launch plan can be built for this definition.
    pub fn is_available(&self) -> bool {
        self.availability == ServerAvailability::Ready && !self.command_candidates.is_empty()
    }

    /// The `initializationOptions` value to send at `initialize` time
    /// (`null` when the server takes none).
    ///
    /// ```
    /// use kestrel_lsp::registry::ServerRegistry;
    /// use kestrel_syntax::Language;
    ///
    /// let registry = ServerRegistry::builtin();
    /// let root = registry.for_language(Language::Rust).unwrap();
    /// assert!(root.initialization_options().is_null());
    /// let clangd = registry.for_language(Language::Cpp).unwrap();
    /// assert_eq!(clangd.initialization_options()["clangdFileStatus"], true);
    /// ```
    pub fn initialization_options(&self) -> Value {
        if self.initialization_options_json.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(self.initialization_options_json).unwrap_or(Value::Null)
        }
    }

    /// The LSP `languageId` for `path`, when the path's extension is a
    /// file of this definition's language (e.g. `".tsx"` maps to
    /// `"typescriptreact"`).
    pub fn language_id_for_path(&self, path: &Path) -> Option<&'static str> {
        match Language::from_path(path) {
            Some(language) if language == self.language => {
                let is_tsx = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("tsx"));
                if is_tsx && self.language_ids.contains(&"typescriptreact") {
                    return Some("typescriptreact");
                }
                self.language_ids.first().copied()
            }
            _ => None,
        }
    }

    /// The workspace root for a file under `start_dir`, using this
    /// definition's markers (see [`find_root`]).
    ///
    /// The strong tier ([`strong_root_markers`](Self::strong_root_markers))
    /// is searched over the whole ancestor chain first — the nearest
    /// ancestor carrying a strong marker wins even when a weak marker
    /// sits closer to the file — and only when no strong marker
    /// exists anywhere above `start_dir` does the weak
    /// [`root_markers`](Self::root_markers) walk (with its `.git` and
    /// start-directory fallbacks) run. Languages with an empty strong
    /// tier behave exactly as [`find_root`] alone.
    pub fn detect_root(&self, start_dir: &Path, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
        if let Some(root) = nearest_with_marker(start_dir, self.strong_root_markers, exists) {
            return root;
        }
        find_root(start_dir, self.root_markers, exists)
    }

    /// The nearest ancestor of `start_dir` carrying a strong-tier
    /// marker ([`strong_root_markers`](Self::strong_root_markers)),
    /// or `None` when the whole chain has none — strictly the
    /// strong tier of [`detect_root`](Self::detect_root), with no
    /// weak-marker, `.git`, or start-directory fallback. Callers
    /// that probe opportunistically (and fall back to the parent
    /// directory when nothing is found) use this so a probe miss is
    /// distinguishable from a hit.
    pub fn detect_strong_root(
        &self,
        start_dir: &Path,
        exists: &dyn Fn(&Path) -> bool,
    ) -> Option<PathBuf> {
        nearest_with_marker(start_dir, self.strong_root_markers, exists)
    }

    /// The `workspace/configuration` document for this server:
    /// `{ "<configuration_section>": { ...defaults..., ...extra... } }`.
    ///
    /// `extra` may be the whole configuration document (its
    /// `<configuration_section>` object is picked out) or the section
    /// value itself. Objects merge key by key with `extra` winning;
    /// a non-object `extra` section replaces the defaults wholesale,
    /// while a `null` extra means no overrides (defaults stand).
    ///
    /// ```
    /// use kestrel_lsp::registry::ServerRegistry;
    /// use kestrel_syntax::Language;
    /// use serde_json::json;
    ///
    /// let registry = ServerRegistry::builtin();
    /// let ra = registry.for_language(Language::Rust).unwrap();
    /// let config = ra.configuration(&json!({ "rust-analyzer": { "check": { "command": "clippy" } } }));
    /// assert_eq!(config["rust-analyzer"]["check"]["command"], "clippy");
    /// ```
    pub fn configuration(&self, extra: &Value) -> Value {
        let section_extra = extra.get(self.configuration_section).unwrap_or(extra);
        let defaults = if self.default_configuration_json.is_empty() {
            json!({})
        } else {
            serde_json::from_str(self.default_configuration_json).unwrap_or_else(|_| json!({}))
        };
        // A null extra means "no overrides" (the plain `build_launch`
        // path), not "replace the section with null": seeding from
        // the defaults must survive it.
        let overlay;
        let overlay = if section_extra.is_null() {
            overlay = json!({});
            &overlay
        } else {
            section_extra
        };
        let merged = merge_json(&defaults, overlay);
        json!({ self.configuration_section: merged })
    }

    /// Builds the launch plan, honouring `effective` settings (the
    /// result of `Settings::for_language(..)`, or `None` for pure
    /// defaults).
    ///
    /// Returns `None` when the server is unavailable (Blood) or
    /// settings disable language servers for this language.
    pub fn build_launch(
        &self,
        effective: Option<&EffectiveLanguageSettings>,
        root: Option<&Path>,
    ) -> Option<LaunchPlan> {
        self.build_launch_inner(effective, root, &Value::Null, None, None)
    }

    /// Like [`ServerDefinition::build_launch`], but `probe` decides
    /// which candidate executable to prefer: the first candidate the
    /// probe accepts wins. When the probe rejects every candidate the
    /// preferred candidate is still used, so the eventual spawn error
    /// names the expected binary on the remote host — unless settings
    /// configure a command, which always wins over probing.
    pub fn build_launch_with_probe(
        &self,
        effective: Option<&EffectiveLanguageSettings>,
        root: Option<&Path>,
        probe: &dyn Fn(&str) -> bool,
    ) -> Option<LaunchPlan> {
        self.build_launch_inner(effective, root, &Value::Null, Some(probe), None)
    }

    /// Like [`ServerDefinition::build_launch`], but constrained to
    /// the executables a probe already confirmed on the target host
    /// (issue #300): the first candidate named in `available` wins,
    /// and when the probe ran but no candidate is available the
    /// result is `None` — nothing is spawned blind, so the caller
    /// can surface "install `<candidate>` on the host" instead of
    /// an opaque spawn failure. Passing an empty `available` means
    /// "probed, nothing found"; callers that have not probed should
    /// use [`ServerDefinition::build_launch`] (blind default) or
    /// [`ServerDefinition::build_launch_with_probe`] instead. A
    /// settings-configured command still always wins over probing,
    /// exactly as in `build_launch_with_probe`.
    pub fn build_launch_with_availability(
        &self,
        effective: Option<&EffectiveLanguageSettings>,
        root: Option<&Path>,
        available: &[&str],
    ) -> Option<LaunchPlan> {
        self.build_launch_inner(effective, root, &Value::Null, None, Some(available))
    }

    /// The host probe for this definition's candidates (issue
    /// #300): a `(program, args)` pair to run on the daemon host —
    /// over the remote protocol's `Exec`, say — that reports which
    /// candidates resolve there. Candidates travel as argv after
    /// the script name and are never interpolated into the script
    /// text, so a candidate string cannot inject shell syntax. The
    /// script prints one `available:<candidate>` line per hit (see
    /// [`PROBE_OUTPUT_PREFIX`]) and always exits 0 when it runs to
    /// completion, so availability is read from stdout via
    /// [`ServerDefinition::available_from_probe_output`], never
    /// from the exit code. `None` when the definition is
    /// unavailable or has no candidates.
    pub fn probe_exec(&self) -> Option<(String, Vec<String>)> {
        if !self.is_available() {
            return None;
        }
        let mut args = vec!["-c".to_string(), PROBE_SCRIPT.to_string(), "sh".to_string()];
        args.extend(self.command_candidates.iter().map(|c| (*c).to_string()));
        Some(("sh".to_string(), args))
    }

    /// Parses the stdout of [`ServerDefinition::probe_exec`] into
    /// the available candidates, in registry preference order and
    /// without duplicates. Lines that are not
    /// `available:<candidate>` markers for a known candidate are
    /// ignored, so incidental shell output cannot manufacture
    /// availability.
    pub fn available_from_probe_output(&self, output: &str) -> Vec<String> {
        let reported: Vec<&str> = output
            .lines()
            .filter_map(|line| line.trim().strip_prefix(PROBE_OUTPUT_PREFIX))
            .collect();
        self.command_candidates
            .iter()
            .filter(|candidate| reported.contains(candidate))
            .map(|candidate| (*candidate).to_string())
            .collect()
    }

    /// Everything the shell needs to probe this server on the
    /// daemon host before spawning it. `None` when no launch is
    /// possible at all (unavailable definition, or settings disable
    /// the server — the same cases where
    /// [`ServerDefinition::build_launch`] returns `None`).
    pub fn probe_request(
        &self,
        effective: Option<&EffectiveLanguageSettings>,
    ) -> Option<ProbeRequest> {
        if !self.is_available() {
            return None;
        }
        if effective.is_some_and(|e| !e.lsp_enabled) {
            return None;
        }
        let configured_command = effective
            .and_then(|e| e.lsp_command.as_deref())
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        // A configured command is launched verbatim, so probing the
        // registry candidates would be skipped work: the probe
        // program stays `None` and the shell spawns directly.
        let (program, args) = match configured_command {
            Some(_) => (None, Vec::new()),
            None => match self.probe_exec() {
                Some((program, args)) => (Some(program), args),
                None => (None, Vec::new()),
            },
        };
        Some(ProbeRequest {
            server_id: self.id.to_string(),
            language: self.language,
            candidates: self
                .command_candidates
                .iter()
                .map(|c| (*c).to_string())
                .collect(),
            configured_command,
            program,
            args,
        })
    }

    /// Like [`ServerDefinition::build_launch`], with extra
    /// `workspace/configuration` values merged into the plan's
    /// configuration document (see [`ServerDefinition::configuration`]).
    pub fn build_launch_with_configuration(
        &self,
        effective: Option<&EffectiveLanguageSettings>,
        root: Option<&Path>,
        configuration_extra: &Value,
    ) -> Option<LaunchPlan> {
        self.build_launch_inner(effective, root, configuration_extra, None, None)
    }

    fn build_launch_inner(
        &self,
        effective: Option<&EffectiveLanguageSettings>,
        root: Option<&Path>,
        configuration_extra: &Value,
        probe: Option<&dyn Fn(&str) -> bool>,
        available: Option<&[&str]>,
    ) -> Option<LaunchPlan> {
        if !self.is_available() {
            return None;
        }
        if effective.is_some_and(|e| !e.lsp_enabled) {
            return None;
        }
        let configured_command = effective
            .and_then(|e| e.lsp_command.as_deref())
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let (command, args) = match configured_command {
            // A configured command takes its configured arguments
            // verbatim: the user owns the whole invocation.
            Some(command) => (
                command.to_string(),
                effective.map_or_else(Vec::new, |e| e.lsp_args.clone()),
            ),
            None => {
                // Availability-constrained launch (issue #300): the
                // probe already ran on the host, so a candidate
                // outside `available` must not be spawned blind.
                let command = if let Some(available) = available {
                    let candidate = self
                        .command_candidates
                        .iter()
                        .find(|candidate| available.contains(candidate))?;
                    (*candidate).to_string()
                } else {
                    match probe {
                        Some(probe) => self
                            .command_candidates
                            .iter()
                            .find(|candidate| probe(candidate))
                            .copied()
                            .unwrap_or(self.command_candidates[0]),
                        None => self.command_candidates[0],
                    }
                    .to_string()
                };
                let mut args: Vec<String> =
                    self.default_args.iter().map(|a| (*a).to_string()).collect();
                if let Some(e) = effective {
                    args.extend(e.lsp_args.iter().cloned());
                }
                // Deterministic workspace storage (jdtls `-data`):
                // default path only, only with a known root, and
                // never duplicate a user-supplied `-data` (issue
                // #257). Configured commands returned above keep
                // their owner's verbatim arguments.
                if !self.workspace_data_suffix.is_empty() && !args.iter().any(|a| a == "-data") {
                    if let Some(root) = root {
                        args.push("-data".to_string());
                        args.push(
                            root.join(self.workspace_data_suffix)
                                .to_string_lossy()
                                .into_owned(),
                        );
                    }
                }
                (command, args)
            }
        };
        Some(LaunchPlan {
            server_id: self.id.to_string(),
            language: self.language,
            command,
            args,
            root_path: root.map(Path::to_path_buf),
            initialization_options: self.initialization_options(),
            configuration: self.configuration(configuration_extra),
            language_ids: self.language_ids.iter().map(|s| (*s).to_string()).collect(),
        })
    }
}

/// What to probe on the daemon host before spawning a language
/// server (issue #300): the registry candidates for one file's
/// language, plus the probe invocation that resolves them there.
/// Build one with [`ServerDefinition::probe_request`], run
/// `program`/`args` on the host (over the remote protocol's
/// `Exec`), then feed the collected stdout to
/// [`ServerDefinition::available_from_probe_output`] and the
/// result to [`ServerDefinition::build_launch_with_availability`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRequest {
    /// [`ServerDefinition::id`] of the definition to probe.
    pub server_id: String,
    /// Language the server will serve.
    pub language: Language,
    /// Candidate executables, in registry preference order (the
    /// same list [`ServerDefinition::command_candidates`] carries).
    pub candidates: Vec<String>,
    /// Settings-configured command, when one replaces the
    /// candidates verbatim. Non-`None` means no probe is needed:
    /// `program`/`args` are empty and the configured command is
    /// launched directly.
    pub configured_command: Option<String>,
    /// Probe program to run on the host (`"sh"`), or `None` when
    /// `configured_command` is set.
    pub program: Option<String>,
    /// Probe arguments, excluding the program name; empty when
    /// `program` is `None`.
    pub args: Vec<String>,
}

/// Everything needed to spawn one language server on a remote host.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchPlan {
    /// [`ServerDefinition::id`] of the chosen definition.
    pub server_id: String,
    /// Language the server will serve.
    pub language: Language,
    /// Executable to run on the remote host.
    pub command: String,
    /// Arguments for [`LaunchPlan::command`].
    pub args: Vec<String>,
    /// Workspace root, when one was detected; `None` for single-file
    /// mode (the server gets no workspace folder).
    pub root_path: Option<PathBuf>,
    /// `initializationOptions` for the `initialize` request.
    pub initialization_options: Value,
    /// Configuration document for `workspace/configuration` replies
    /// (see [`ServerDefinition::configuration`]).
    pub configuration: Value,
    /// LSP `languageId`s this server accepts.
    pub language_ids: Vec<String>,
}

impl LaunchPlan {
    /// Builds the `initialize` request parameters for this plan:
    /// `rootUri` and `workspaceFolders` from [`root_path`](#structfield.root_path)
    /// (as a `file://` URI), [`initialization_options`](#structfield.initialization_options)
    /// forwarded when non-null, and Kestrel client info. A missing
    /// root yields single-file mode (both root fields empty), and a
    /// root that cannot form a URI is dropped rather than sent
    /// malformed.
    ///
    /// This is the plan-aware counterpart of
    /// [`crate::client::initialize_params`], which knows nothing
    /// about registry plans: without it, a plan's root and
    /// initialization options silently never reach the server
    /// (issue #257). Callers supply the client capabilities
    /// (usually [`crate::default_client_capabilities`]).
    ///
    /// ```
    /// use std::path::Path;
    ///
    /// use kestrel_lsp::registry::ServerRegistry;
    /// use kestrel_lsp::default_client_capabilities;
    /// use kestrel_syntax::Language;
    ///
    /// let registry = ServerRegistry::builtin();
    /// let plan = registry
    ///     .for_language(Language::Java)
    ///     .unwrap()
    ///     .build_launch(None, Some(Path::new("/ws/advent-of-code")))
    ///     .unwrap();
    /// let params = plan.initialize_params(default_client_capabilities());
    /// assert_eq!(
    ///     params.root_uri.as_ref().map(|u| u.as_str()),
    ///     Some("file:///ws/advent-of-code")
    /// );
    /// assert_eq!(params.workspace_folders.as_ref().unwrap().len(), 1);
    /// assert!(params.initialization_options.is_none());
    /// ```
    // rootUri is deprecated by the LSP spec in favour of
    // workspaceFolders, but older servers (and jdtls's fallback
    // path) still read it; sending both is harmless and maximally
    // compatible, so the deprecation is allowed here deliberately.
    #[allow(deprecated)]
    pub fn initialize_params(&self, capabilities: ClientCapabilities) -> InitializeParams {
        let (root_uri, workspace_folders) = match &self.root_path {
            Some(root) => {
                let uri = Uri::from_str(&crate::remote::path_to_file_uri(&root.to_string_lossy()));
                match uri {
                    Ok(uri) => {
                        let name = root
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "workspace".to_string());
                        let folder = WorkspaceFolder {
                            uri: uri.clone(),
                            name,
                        };
                        (Some(uri), Some(vec![folder]))
                    }
                    Err(_) => (None, None),
                }
            }
            None => (None, None),
        };
        InitializeParams {
            process_id: None,
            root_uri,
            initialization_options: if self.initialization_options.is_null() {
                None
            } else {
                Some(self.initialization_options.clone())
            },
            capabilities,
            trace: None,
            workspace_folders,
            client_info: Some(ClientInfo {
                name: "kestrel".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            locale: None,
            work_done_progress_params: lsp_types::WorkDoneProgressParams {
                work_done_token: None,
            },
            ..Default::default()
        }
    }
}

/// Deep-merges `overlay` onto `base`: two objects merge key by key
/// (recursively), anything else replaces. `null` values in `overlay`
/// delete the key, mirroring settings layers.
fn merge_json(base: &Value, overlay: &Value) -> Value {
    match (base, overlay) {
        (Value::Object(base_obj), Value::Object(overlay_obj)) => {
            let mut out = base_obj.clone();
            for (key, value) in overlay_obj {
                if value.is_null() {
                    out.remove(key);
                } else if let Some(existing) = out.get(key).cloned() {
                    out.insert(key.clone(), merge_json(&existing, value));
                } else {
                    out.insert(key.clone(), value.clone());
                }
            }
            Value::Object(out)
        }
        _ => overlay.clone(),
    }
}

/// Finds the workspace root at or above `start_dir`.
///
/// The nearest ancestor directory (including `start_dir` itself)
/// containing any of `markers` wins; markers are plain file or
/// directory *names* joined onto each ancestor. When none match, the
/// nearest ancestor containing a `.git` entry wins. Otherwise
/// `start_dir` itself is returned (single-file mode), so the result
/// is always `start_dir` or one of its ancestors.
///
/// `exists` is injected: the local filesystem in tests and on the
/// shell side, the remote host's filesystem when the daemon spawns
/// the server.
pub fn find_root(start_dir: &Path, markers: &[&str], exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    if let Some(root) = nearest_with_marker(start_dir, markers, exists) {
        return root;
    }
    if let Some(root) = nearest_with_marker(start_dir, &[VCS_MARKER], exists) {
        return root;
    }
    start_dir.to_path_buf()
}

/// The nearest ancestor of `start_dir` (itself included) containing
/// any of `markers`, or `None`. A `start_dir` with no parent still
/// checks itself.
fn nearest_with_marker(
    start_dir: &Path,
    markers: &[&str],
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if markers.is_empty() {
        return None;
    }
    for ancestor in start_dir.ancestors() {
        if markers.iter().any(|m| exists(&ancestor.join(m))) {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// The registry of language-server definitions for every launch
/// language in [`Language::ALL`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRegistry {
    definitions: Vec<ServerDefinition>,
}

impl ServerRegistry {
    /// The builtin registry: sourcekit-lsp (Swift), rust-analyzer
    /// (Rust), clangd (C and C++), basedpyright/pyright (Python),
    /// typescript-language-server (TypeScript), jdtls (Java, Gradle
    /// projects), and the Blood TBD slot (awaiting upstream).
    pub fn builtin() -> Self {
        Self {
            definitions: vec![
                ServerDefinition {
                    id: "sourcekit-lsp",
                    language: Language::Swift,
                    language_ids: &["swift"],
                    command_candidates: &["sourcekit-lsp"],
                    default_args: &[],
                    root_markers: &["Package.swift"],
                    strong_root_markers: &[],
                    workspace_data_suffix: "",
                    initialization_options_json: "",
                    configuration_section: "sourcekit-lsp",
                    default_configuration_json: "",
                    availability: ServerAvailability::Ready,
                },
                ServerDefinition {
                    id: "blood",
                    language: Language::Blood,
                    // TODO: fill in once the Blood compiler ships
                    // (blood-lang.org); until then no launch is possible.
                    language_ids: &[],
                    command_candidates: &[],
                    default_args: &[],
                    root_markers: &[],
                    strong_root_markers: &[],
                    workspace_data_suffix: "",
                    initialization_options_json: "",
                    configuration_section: "blood",
                    default_configuration_json: "",
                    availability: ServerAvailability::AwaitingUpstream,
                },
                ServerDefinition {
                    id: "rust-analyzer",
                    language: Language::Rust,
                    language_ids: &["rust"],
                    command_candidates: &["rust-analyzer"],
                    default_args: &[],
                    root_markers: &["Cargo.toml", "rust-toolchain.toml", "rust-toolchain"],
                    strong_root_markers: &[],
                    workspace_data_suffix: "",
                    initialization_options_json: "",
                    configuration_section: "rust-analyzer",
                    default_configuration_json: "",
                    availability: ServerAvailability::Ready,
                },
                ServerDefinition {
                    id: "clangd",
                    language: Language::Cpp,
                    language_ids: &["cpp"],
                    command_candidates: &["clangd"],
                    default_args: &[],
                    root_markers: CLANGD_ROOT_MARKERS,
                    strong_root_markers: &[],
                    workspace_data_suffix: "",
                    initialization_options_json: r#"{"clangdFileStatus":true}"#,
                    configuration_section: "clangd",
                    default_configuration_json: "",
                    availability: ServerAvailability::Ready,
                },
                ServerDefinition {
                    id: "clangd",
                    language: Language::C,
                    language_ids: &["c"],
                    command_candidates: &["clangd"],
                    default_args: &[],
                    root_markers: CLANGD_ROOT_MARKERS,
                    strong_root_markers: &[],
                    workspace_data_suffix: "",
                    initialization_options_json: r#"{"clangdFileStatus":true}"#,
                    configuration_section: "clangd",
                    default_configuration_json: "",
                    availability: ServerAvailability::Ready,
                },
                ServerDefinition {
                    id: "basedpyright",
                    language: Language::Python,
                    language_ids: &["python"],
                    command_candidates: &["basedpyright-langserver", "pyright-langserver"],
                    default_args: &["--stdio"],
                    root_markers: &[
                        "pyproject.toml",
                        "pyrightconfig.json",
                        "setup.py",
                        "Pipfile",
                    ],
                    strong_root_markers: &[],
                    workspace_data_suffix: "",
                    initialization_options_json: "",
                    configuration_section: "pyright",
                    default_configuration_json: "",
                    availability: ServerAvailability::Ready,
                },
                ServerDefinition {
                    id: "typescript-language-server",
                    language: Language::TypeScript,
                    language_ids: &["typescript", "typescriptreact"],
                    command_candidates: &["typescript-language-server"],
                    default_args: &["--stdio"],
                    root_markers: &["tsconfig.json", "jsconfig.json", "package.json"],
                    strong_root_markers: &[],
                    workspace_data_suffix: "",
                    initialization_options_json: "",
                    configuration_section: "typescript",
                    default_configuration_json: "",
                    availability: ServerAvailability::Ready,
                },
                // TSX is its own Language variant in kestrel-syntax
                // (separate tree-sitter grammar) but the same server:
                // documents sync as typescriptreact.
                ServerDefinition {
                    id: "typescript-language-server",
                    language: Language::Tsx,
                    language_ids: &["typescriptreact"],
                    command_candidates: &["typescript-language-server"],
                    default_args: &["--stdio"],
                    root_markers: &["tsconfig.json", "jsconfig.json", "package.json"],
                    strong_root_markers: &[],
                    workspace_data_suffix: "",
                    initialization_options_json: "",
                    configuration_section: "typescript",
                    default_configuration_json: "",
                    availability: ServerAvailability::Ready,
                },
                // Java via Eclipse JDT LS on the remote host. The
                // `jdtls` launcher script is the conventional entry
                // point; projects that manage the server differently
                // override `lsp.command` in settings. Root markers are
                // tiered (issue #256): the Gradle `settings` files are
                // strong markers searched over the whole ancestor
                // chain first, so a subproject `build.gradle.kts`
                // never shadows the settings root that defines the
                // build; the build files, `pom.xml` (Maven layouts,
                // issues #103/#196) and `gradlew` are the weak tier.
                // `initializationOptions`
                // stays empty (jdtls needs none for a standard
                // launcher); the defaults below ride
                // `workspace/configuration` instead — notably
                // `updateBuildConfiguration: automatic`, since the
                // stock `interactive` default prompts on the remote
                // host where an iPad client cannot answer, and no
                // silent import-organising on save.
                ServerDefinition {
                    id: "jdtls",
                    language: Language::Java,
                    language_ids: &["java"],
                    command_candidates: &["jdtls"],
                    default_args: &[],
                    root_markers: &["build.gradle", "build.gradle.kts", "pom.xml", "gradlew"],
                    strong_root_markers: &["settings.gradle", "settings.gradle.kts"],
                    // Explicit Eclipse workspace storage under the
                    // project's (already default-ignored) .gradle dir:
                    // deterministic per project instead of whatever a
                    // distro wrapper derives from the cwd basename
                    // (issue #257). Appended only on the default
                    // launch path — a configured command/shell args
                    // stay verbatim.
                    workspace_data_suffix: ".gradle/jdtls-workspace",
                    initialization_options_json: "",
                    configuration_section: "java",
                    default_configuration_json: r#"{"format":{"enabled":true},"completion":{"enabled":true},"signatureHelp":{"enabled":true},"configuration":{"updateBuildConfiguration":"automatic"},"saveActions":{"organizeImports":false}}"#,
                    availability: ServerAvailability::Ready,
                },
            ],
        }
    }

    /// Every definition, in [`Language::ALL`] order.
    pub fn definitions(&self) -> &[ServerDefinition] {
        &self.definitions
    }

    /// The definition serving `language` (Blood included, as the TBD
    /// slot).
    pub fn for_language(&self, language: Language) -> Option<&ServerDefinition> {
        self.definitions.iter().find(|d| d.language == language)
    }

    /// The definition accepting LSP `language_id` (`"cpp"`, `"c"`,
    /// `"typescriptreact"`, …).
    pub fn for_language_id(&self, language_id: &str) -> Option<&ServerDefinition> {
        self.definitions
            .iter()
            .find(|d| d.language_ids.contains(&language_id))
    }

    /// The definition for the language detected from `path`'s
    /// extension.
    pub fn for_path(&self, path: &Path) -> Option<&ServerDefinition> {
        Language::from_path(path).and_then(|language| self.for_language(language))
    }

    /// The local-filesystem workspace root for `file`: the nearest
    /// marker ancestor of the file's parent directory, falling back
    /// to `.git`, then to the parent directory itself. A bare file
    /// name (no parent) yields the empty path's root handling of
    /// [`find_root`] — the current directory.
    pub fn root_for_file(&self, file: &Path) -> PathBuf {
        let start = file.parent().unwrap_or_else(|| Path::new(""));
        match self.for_path(file) {
            Some(definition) => definition.detect_root(start, &|p: &Path| p.exists()),
            None => start.to_path_buf(),
        }
    }

    /// Builds a launch plan for the file at `path` end to end: the
    /// language comes from the extension, the root from marker
    /// detection above the file's `parent()` (which must be the
    /// directory the file lives in — pass `path.parent()` yourself
    /// when the file is a bare name), and command/args/enabled from
    /// `settings.for_language(..)`.
    ///
    /// Returns `None` for unknown extensions, Blood, and
    /// settings-disabled languages.
    pub fn launch_for_path(
        &self,
        path: &Path,
        settings: &kestrel_settings::Settings,
        exists: &dyn Fn(&Path) -> bool,
    ) -> Option<LaunchPlan> {
        let definition = self.for_path(path)?;
        let start_dir = path.parent().unwrap_or_else(|| Path::new(""));
        let root = definition.detect_root(start_dir, exists);
        let effective = settings.for_language(definition.language.name());
        definition.build_launch(Some(&effective), Some(&root))
    }

    /// Like [`ServerRegistry::launch_for_path`], but `probe`
    /// decides which candidate executable on the target host to
    /// launch (issue #300) — the production-shaped entry point
    /// `launch_for_path` alone never had, since it always takes
    /// `command_candidates[0]` (for Java, blindly `"jdtls"`). When
    /// the probe rejects every candidate the preferred candidate
    /// is still used, so a spawn error names it; use
    /// [`ServerRegistry::launch_for_path_with_availability`] when
    /// the probe already ran and a missing server must yield no
    /// launch at all.
    pub fn launch_for_path_with_probe(
        &self,
        path: &Path,
        settings: &kestrel_settings::Settings,
        exists: &dyn Fn(&Path) -> bool,
        probe: &dyn Fn(&str) -> bool,
    ) -> Option<LaunchPlan> {
        let definition = self.for_path(path)?;
        let start_dir = path.parent().unwrap_or_else(|| Path::new(""));
        let root = definition.detect_root(start_dir, exists);
        let effective = settings.for_language(definition.language.name());
        definition.build_launch_with_probe(Some(&effective), Some(&root), probe)
    }

    /// Like [`ServerRegistry::launch_for_path_with_probe`], but
    /// constrained to the executables `available` already
    /// confirmed on the target host (e.g. parsed from a probe
    /// round-trip via
    /// [`ServerDefinition::available_from_probe_output`]): when no
    /// candidate is available — the host has no `jdtls` on its
    /// PATH — the result is `None` and nothing should be spawned
    /// (issue #300). A settings-configured command still wins.
    pub fn launch_for_path_with_availability(
        &self,
        path: &Path,
        settings: &kestrel_settings::Settings,
        exists: &dyn Fn(&Path) -> bool,
        available: &[&str],
    ) -> Option<LaunchPlan> {
        let definition = self.for_path(path)?;
        let start_dir = path.parent().unwrap_or_else(|| Path::new(""));
        let root = definition.detect_root(start_dir, exists);
        let effective = settings.for_language(definition.language.name());
        definition.build_launch_with_availability(Some(&effective), Some(&root), available)
    }
}

impl Default for ServerRegistry {
    fn default() -> Self {
        Self::builtin()
    }
}

/// Crash-restart policy for one language server.
///
/// Servers run on a remote host over SSH, so restarts are not free:
/// the tracker bounds them to [`RestartPolicy::max_restarts`] inside
/// [`RestartPolicy::window`], backing off exponentially from
/// [`RestartPolicy::backoff_base`] up to
/// [`RestartPolicy::backoff_max`]. A process that stayed up for
/// [`RestartPolicy::stable_after`] is presumed healthy, so its exit
/// starts from a fresh budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    /// Maximum restarts allowed inside [`RestartPolicy::window`]
    /// before giving up. `0` means never restart.
    pub max_restarts: u32,
    /// Sliding window within which restarts are counted.
    pub window: Duration,
    /// Delay before the first restart; doubles per consecutive
    /// restart.
    pub backoff_base: Duration,
    /// Upper bound for the restart delay.
    pub backoff_max: Duration,
    /// Uptime at or beyond which a run counts as stable and resets
    /// the restart budget.
    pub stable_after: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 3,
            window: Duration::from_secs(60),
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
        }
    }
}

impl RestartPolicy {
    /// Delay before restart number `attempt + 1` (zero-based):
    /// `backoff_base * 2^attempt`, capped at `backoff_max`. Always
    /// `<= backoff_max`, even for a misconfigured policy with
    /// `backoff_base > backoff_max` (the cap wins) and for huge
    /// attempts (the multiplication saturates before capping).
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// use kestrel_lsp::registry::RestartPolicy;
    ///
    /// let policy = RestartPolicy::default();
    /// assert_eq!(policy.backoff_delay(0), Duration::from_secs(1));
    /// assert_eq!(policy.backoff_delay(1), Duration::from_secs(2));
    /// assert_eq!(policy.backoff_delay(2), Duration::from_secs(4));
    /// assert_eq!(policy.backoff_delay(10), Duration::from_secs(30));
    /// ```
    pub fn backoff_delay(&self, attempt: u32) -> Duration {
        let factor = 1u32.checked_shl(attempt.min(31)).unwrap_or(u32::MAX);
        self.backoff_base
            .checked_mul(factor)
            .unwrap_or(Duration::MAX)
            .min(self.backoff_max)
    }

    /// Whether `restarts_in_window` prior restarts still leave budget
    /// for one more.
    pub fn allows_restart(&self, restarts_in_window: u32) -> bool {
        restarts_in_window < self.max_restarts
    }
}

/// Snapshot health of one language server, as tracked by
/// [`ServerHealthTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerHealth {
    /// Not running (never started, or stopped intentionally).
    Stopped,
    /// Process launched, `initialize` not yet answered.
    Starting,
    /// Server is serving requests.
    Ready,
    /// Crashed; a restart is scheduled after `delay`.
    Restarting {
        /// 1-based restart number about to be attempted.
        attempt: u32,
        /// Wait before relaunching.
        delay: Duration,
    },
    /// Crash-looping: the restart budget is exhausted.
    Failed {
        /// Restarts already spent inside the policy window.
        restarts_in_window: u32,
    },
}

/// What [`ServerHealthTracker::on_exit`] decided after a process exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDecision {
    /// Intentional shutdown (or the tracker stopped): do not relaunch.
    Stop,
    /// Relaunch after `delay`; `attempt` is the 1-based restart number.
    Restart {
        /// 1-based restart number being scheduled.
        attempt: u32,
        /// Wait before relaunching.
        delay: Duration,
    },
    /// The restart budget is exhausted; surface the failure.
    GiveUp,
}

/// Tracks one server's lifecycle and decides restarts.
///
/// Feed it [`ServerHealthTracker::on_starting`],
/// [`ServerHealthTracker::on_ready`] and
/// [`ServerHealthTracker::on_exit`] as the process moves; the clock
/// is injected (`Instant` parameters) so behaviour is deterministic
/// in tests.
///
/// ```
/// use std::time::{Duration, Instant};
///
/// use kestrel_lsp::registry::{RestartDecision, RestartPolicy, ServerHealthTracker};
///
/// let mut tracker = ServerHealthTracker::new(RestartPolicy::default());
/// let t0 = Instant::now();
/// tracker.on_starting(t0);
/// tracker.on_ready(t0 + Duration::from_millis(200));
/// // A crash shortly after start: restart number 1 after the base delay.
/// let decision = tracker.on_exit(t0 + Duration::from_secs(1), false);
/// assert_eq!(
///     decision,
///     RestartDecision::Restart { attempt: 1, delay: Duration::from_secs(1) }
/// );
/// ```
#[derive(Debug, Clone)]
pub struct ServerHealthTracker {
    policy: RestartPolicy,
    health: ServerHealth,
    restart_times: VecDeque<Instant>,
    started_at: Option<Instant>,
    total_restarts: u32,
}

impl ServerHealthTracker {
    /// A tracker with `policy`, currently [`ServerHealth::Stopped`].
    pub fn new(policy: RestartPolicy) -> Self {
        Self {
            policy,
            health: ServerHealth::Stopped,
            restart_times: VecDeque::new(),
            started_at: None,
            total_restarts: 0,
        }
    }

    /// The policy this tracker enforces.
    pub fn policy(&self) -> RestartPolicy {
        self.policy
    }

    /// Current health snapshot.
    pub fn health(&self) -> ServerHealth {
        self.health
    }

    /// Total restarts scheduled over the tracker's lifetime.
    pub fn total_restarts(&self) -> u32 {
        self.total_restarts
    }

    /// Restarts already spent inside the policy window ending at
    /// `now` (read-only; prunes nothing).
    pub fn restarts_in_window(&self, now: Instant) -> u32 {
        self.restart_times
            .iter()
            .filter(|t| now.duration_since(**t) < self.policy.window)
            .count() as u32
    }

    /// The process was launched at `now`.
    pub fn on_starting(&mut self, now: Instant) {
        self.started_at = Some(now);
        self.health = ServerHealth::Starting;
    }

    /// The server answered `initialize` and is serving at `now`.
    pub fn on_ready(&mut self, now: Instant) {
        if self.started_at.is_none() {
            self.started_at = Some(now);
        }
        self.health = ServerHealth::Ready;
    }

    /// The process exited at `now`.
    ///
    /// * `intentional` (our own shutdown) → [`RestartDecision::Stop`].
    /// * A run of at least [`RestartPolicy::stable_after`] resets the
    ///   restart budget before deciding.
    /// * Otherwise the crash counts against the window: within budget
    ///   the decision is [`RestartDecision::Restart`] with exponential
    ///   backoff; exhausted, [`RestartDecision::GiveUp`].
    pub fn on_exit(&mut self, now: Instant, intentional: bool) -> RestartDecision {
        let started_at = self.started_at.take();
        if intentional {
            self.health = ServerHealth::Stopped;
            self.restart_times.clear();
            return RestartDecision::Stop;
        }
        if started_at.is_some_and(|t| now.duration_since(t) >= self.policy.stable_after) {
            self.restart_times.clear();
        }
        self.prune_window(now);
        let spent = self.restart_times.len() as u32;
        if !self.policy.allows_restart(spent) {
            self.health = ServerHealth::Failed {
                restarts_in_window: spent,
            };
            return RestartDecision::GiveUp;
        }
        let delay = self.policy.backoff_delay(spent);
        let attempt = spent + 1;
        self.restart_times.push_back(now);
        self.total_restarts = self.total_restarts.saturating_add(1);
        self.health = ServerHealth::Restarting { attempt, delay };
        RestartDecision::Restart { attempt, delay }
    }

    /// Drops restart timestamps at or beyond the window ending at `now`.
    fn prune_window(&mut self, now: Instant) {
        while let Some(front) = self.restart_times.front() {
            if now.duration_since(*front) >= self.policy.window {
                self.restart_times.pop_front();
            } else {
                break;
            }
        }
    }
}

impl Default for ServerHealthTracker {
    fn default() -> Self {
        Self::new(RestartPolicy::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn exists_from(paths: &[&str]) -> impl Fn(&Path) -> bool {
        let set: HashSet<PathBuf> = paths.iter().map(PathBuf::from).collect();
        move |p: &Path| set.contains(p)
    }

    #[test]
    fn builtin_covers_all_languages_once() {
        let registry = ServerRegistry::builtin();
        assert_eq!(registry.definitions().len(), Language::ALL.len());
        for language in Language::ALL {
            let definition = registry
                .for_language(language)
                .unwrap_or_else(|| panic!("no definition for {}", language.name()));
            assert_eq!(definition.language, language);
        }
        // Definitions follow Language::ALL order.
        for (definition, language) in registry.definitions().iter().zip(Language::ALL) {
            assert_eq!(definition.language, language);
        }
    }

    #[test]
    fn blood_is_an_unavailable_tbd_slot() {
        let registry = ServerRegistry::builtin();
        let blood = registry.for_language(Language::Blood).unwrap();
        assert_eq!(blood.availability, ServerAvailability::AwaitingUpstream);
        assert!(!blood.is_available());
        assert!(blood.build_launch(None, Some(Path::new("/ws"))).is_none());
        let settings = kestrel_settings::Settings::default();
        assert!(registry
            .launch_for_path(Path::new("/ws/main.blood"), &settings, &|_| true)
            .is_none());
    }

    #[test]
    fn default_commands_and_args_per_language() {
        let registry = ServerRegistry::builtin();
        let cases: [(Language, &str, &[&str]); 8] = [
            (Language::Swift, "sourcekit-lsp", &[]),
            (Language::Rust, "rust-analyzer", &[]),
            (Language::Cpp, "clangd", &[]),
            (Language::C, "clangd", &[]),
            (Language::Python, "basedpyright-langserver", &["--stdio"]),
            (
                Language::TypeScript,
                "typescript-language-server",
                &["--stdio"],
            ),
            (Language::Tsx, "typescript-language-server", &["--stdio"]),
            // Java's default launch carries the explicit workspace
            // storage dir under the known root (issue #257).
            (
                Language::Java,
                "jdtls",
                &["-data", "/ws/.gradle/jdtls-workspace"],
            ),
        ];
        for (language, command, args) in cases {
            let definition = registry.for_language(language).unwrap();
            let plan = definition
                .build_launch(None, Some(Path::new("/ws")))
                .unwrap_or_else(|| panic!("no launch plan for {}", language.name()));
            assert_eq!(plan.command, command, "{}", language.name());
            assert_eq!(
                plan.args,
                args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
                "{}",
                language.name()
            );
            assert_eq!(plan.language, language);
        }
        // C and C++ share one server id; Python prefers basedpyright.
        assert_eq!(
            registry.for_language(Language::C).unwrap().id,
            registry.for_language(Language::Cpp).unwrap().id
        );
        assert_eq!(
            registry
                .for_language(Language::Python)
                .unwrap()
                .command_candidates,
            ["basedpyright-langserver", "pyright-langserver"]
        );
    }

    #[test]
    fn language_lookup_by_id_and_path() {
        let registry = ServerRegistry::builtin();
        assert_eq!(
            registry.for_language_id("cpp").unwrap().language,
            Language::Cpp
        );
        assert_eq!(registry.for_language_id("c").unwrap().language, Language::C);
        assert_eq!(
            registry
                .for_language_id("typescriptreact")
                .unwrap()
                .language,
            Language::TypeScript
        );
        assert!(registry.for_language_id("objective-c").is_none());
        assert_eq!(
            registry
                .for_path(Path::new("a/b/main.rs"))
                .unwrap()
                .language,
            Language::Rust
        );
        assert!(registry.for_path(Path::new("a/b/Makefile")).is_none());

        let ts = registry.for_language(Language::TypeScript).unwrap();
        assert_eq!(
            ts.language_id_for_path(Path::new("src/app.ts")),
            Some("typescript")
        );
        assert_eq!(ts.language_id_for_path(Path::new("src/main.rs")), None);
        // `.tsx` is its own Language variant served by the same server.
        let tsx = registry.for_language(Language::Tsx).unwrap();
        assert_eq!(
            tsx.language_id_for_path(Path::new("src/app.tsx")),
            Some("typescriptreact")
        );
        assert_eq!(
            tsx.language_id_for_path(Path::new("src/app.TSX")),
            Some("typescriptreact")
        );
        assert_eq!(tsx.language_id_for_path(Path::new("src/app.ts")), None);
        assert_eq!(
            registry
                .for_path(Path::new("src/app.tsx"))
                .unwrap()
                .language,
            Language::Tsx
        );
        // Java resolves by extension and by LSP language id (issue #103).
        let java = registry.for_language(Language::Java).unwrap();
        assert_eq!(
            java.language_id_for_path(Path::new("Day01.java")),
            Some("java")
        );
        assert_eq!(
            registry.for_language_id("java").unwrap().language,
            Language::Java
        );
        assert_eq!(
            registry
                .for_path(Path::new("src/main/java/aoc/day01/Day01.java"))
                .unwrap()
                .language,
            Language::Java
        );
    }

    #[test]
    fn settings_disable_and_command_override() {
        let registry = ServerRegistry::builtin();
        let rust = registry.for_language(Language::Rust).unwrap();

        // Disabled in settings -> no plan.
        let settings = kestrel_settings::Settings {
            lsp: Some(kestrel_settings::LspSettings {
                enabled: false,
                command: None,
                args: Vec::new(),
            }),
            ..Default::default()
        };
        let effective = settings.for_language("rust");
        assert!(rust.build_launch(Some(&effective), None).is_none());

        // Per-language disable only affects that language.
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "rust".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: Some(false),
                    command: None,
                    args: None,
                }),
            },
        );
        assert!(rust
            .build_launch(Some(&settings.for_language("rust")), None)
            .is_none());
        let swift = registry.for_language(Language::Swift).unwrap();
        assert!(swift
            .build_launch(Some(&settings.for_language("swift")), None)
            .is_some());

        // A configured command takes configured args verbatim (no
        // defaults added, none dropped).
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "python".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: None,
                    command: Some("my-pyright".to_string()),
                    args: Some(vec!["--custom".to_string()]),
                }),
            },
        );
        let python = registry.for_language(Language::Python).unwrap();
        let plan = python
            .build_launch(Some(&settings.for_language("python")), None)
            .unwrap();
        assert_eq!(plan.command, "my-pyright");
        assert_eq!(plan.args, ["--custom"]);
    }

    #[test]
    fn settings_extra_args_append_to_defaults_without_command_override() {
        let registry = ServerRegistry::builtin();
        let ts = registry.for_language(Language::TypeScript).unwrap();
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "typescript".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: None,
                    command: None,
                    args: Some(vec!["--logVerbosity".to_string(), "verbose".to_string()]),
                }),
            },
        );
        let plan = ts
            .build_launch(Some(&settings.for_language("typescript")), None)
            .unwrap();
        assert_eq!(plan.command, "typescript-language-server");
        assert_eq!(plan.args, ["--stdio", "--logVerbosity", "verbose"]);
    }

    #[test]
    fn probe_picks_first_available_candidate() {
        let registry = ServerRegistry::builtin();
        let python = registry.for_language(Language::Python).unwrap();
        // basedpyright missing on the host: fall back to pyright.
        let plan = python
            .build_launch_with_probe(None, None, &|c| c == "pyright-langserver")
            .unwrap();
        assert_eq!(plan.command, "pyright-langserver");
        assert_eq!(plan.args, ["--stdio"]);
        // Nothing available: still the preferred candidate, so the
        // spawn error names it.
        let plan = python
            .build_launch_with_probe(None, None, &|_| false)
            .unwrap();
        assert_eq!(plan.command, "basedpyright-langserver");
        // A configured command beats probing entirely.
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "python".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: None,
                    command: Some("configured".to_string()),
                    args: None,
                }),
            },
        );
        let effective = settings.for_language("python");
        let plan = python
            .build_launch_with_probe(Some(&effective), None, &|_| false)
            .unwrap();
        assert_eq!(plan.command, "configured");
    }

    #[test]
    fn availability_constrains_launch_and_missing_server_yields_none() {
        let registry = ServerRegistry::builtin();
        let python = registry.for_language(Language::Python).unwrap();
        // Only the fallback probed available: it wins, defaults kept.
        let plan = python
            .build_launch_with_availability(None, None, &["pyright-langserver"])
            .unwrap();
        assert_eq!(plan.command, "pyright-langserver");
        assert_eq!(plan.args, ["--stdio"]);
        // Preference order follows the registry, not the probe list.
        let plan = python
            .build_launch_with_availability(
                None,
                None,
                &["pyright-langserver", "basedpyright-langserver"],
            )
            .unwrap();
        assert_eq!(plan.command, "basedpyright-langserver");
        // Probed, nothing there: no plan (issue #300) — unlike
        // build_launch_with_probe, which falls back blind.
        assert!(python
            .build_launch_with_availability(None, None, &[])
            .is_none());
        assert!(python
            .build_launch_with_availability(None, None, &["unrelated-tool"])
            .is_none());
        // jdtls: present keeps the -data workspace arg; absent is
        // None even though build_launch would blindly return jdtls.
        let java = registry.for_language(Language::Java).unwrap();
        let plan = java
            .build_launch_with_availability(None, Some(Path::new("/ws")), &["jdtls"])
            .unwrap();
        assert_eq!(plan.command, "jdtls");
        assert!(plan.args.contains(&"-data".to_string()));
        assert!(java
            .build_launch_with_availability(None, Some(Path::new("/ws")), &[])
            .is_none());
        assert!(java.build_launch(None, Some(Path::new("/ws"))).is_some());

        // A configured command beats availability, even "nothing
        // available" — the user owns that invocation.
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "java".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: None,
                    command: Some("/opt/jdtls/bin/jdtls".to_string()),
                    args: None,
                }),
            },
        );
        let effective = settings.for_language("java");
        let plan = java
            .build_launch_with_availability(Some(&effective), None, &[])
            .unwrap();
        assert_eq!(plan.command, "/opt/jdtls/bin/jdtls");
        // Disabled in settings stays disabled under availability.
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "java".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: Some(false),
                    command: None,
                    args: None,
                }),
            },
        );
        let effective = settings.for_language("java");
        assert!(java
            .build_launch_with_availability(Some(&effective), None, &["jdtls"])
            .is_none());
        // Blood stays unavailable whatever probed "available".
        let blood = registry.for_language(Language::Blood).unwrap();
        assert!(blood
            .build_launch_with_availability(None, None, &["blood"])
            .is_none());
    }

    #[test]
    fn probe_exec_shape_and_output_parsing() {
        let registry = ServerRegistry::builtin();
        let python = registry.for_language(Language::Python).unwrap();
        let (program, args) = python.probe_exec().unwrap();
        assert_eq!(program, "sh");
        assert_eq!(args[0], "-c");
        assert_eq!(args[2], "sh");
        // Candidates travel as argv, never inside the script text.
        assert!(!args[1].contains("basedpyright-langserver"));
        assert!(!args[1].contains("pyright-langserver"));
        assert_eq!(args[3..], ["basedpyright-langserver", "pyright-langserver"]);
        assert!(args[1].contains("command -v"));
        assert!(args[1].contains(PROBE_OUTPUT_PREFIX));

        // Parser: registry order, deduped, strict markers only.
        let output = "available:pyright-langserver\nnoise line\n\
                      available:basedpyright-langserver\navailable:pyright-langserver\n";
        assert_eq!(
            python.available_from_probe_output(output),
            ["basedpyright-langserver", "pyright-langserver"]
        );
        assert!(python.available_from_probe_output("").is_empty());
        assert!(python
            .available_from_probe_output("/usr/bin/basedpyright-langserver\n")
            .is_empty());
        assert!(python
            .available_from_probe_output("available:clangd\n")
            .is_empty());
        // Whitespace around a marker line is tolerated.
        assert_eq!(
            python.available_from_probe_output("  available:pyright-langserver  \n"),
            ["pyright-langserver"]
        );

        // Blood has nothing to probe.
        let blood = registry.for_language(Language::Blood).unwrap();
        assert!(blood.probe_exec().is_none());
        assert!(blood
            .available_from_probe_output("available:blood\n")
            .is_empty());
    }

    #[test]
    fn probe_request_skips_probe_for_configured_command() {
        let registry = ServerRegistry::builtin();
        let java = registry.for_language(Language::Java).unwrap();
        let request = java.probe_request(None).unwrap();
        assert_eq!(request.server_id, "jdtls");
        assert_eq!(request.language, Language::Java);
        assert_eq!(request.candidates, ["jdtls"]);
        assert_eq!(request.configured_command, None);
        assert_eq!(request.program.as_deref(), Some("sh"));
        assert_eq!(request.args.first().map(String::as_str), Some("-c"));

        // Configured command: candidates still listed, probe gone.
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "java".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: None,
                    command: Some("  /opt/jdtls/bin/jdtls  ".to_string()),
                    args: None,
                }),
            },
        );
        let effective = settings.for_language("java");
        let request = java.probe_request(Some(&effective)).unwrap();
        assert_eq!(
            request.configured_command.as_deref(),
            Some("/opt/jdtls/bin/jdtls")
        );
        assert_eq!(request.program, None);
        assert!(request.args.is_empty());
        assert_eq!(request.candidates, ["jdtls"]);

        // Disabled -> no request; Blood -> no request.
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "java".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: Some(false),
                    command: None,
                    args: None,
                }),
            },
        );
        let effective = settings.for_language("java");
        assert!(java.probe_request(Some(&effective)).is_none());
        let blood = registry.for_language(Language::Blood).unwrap();
        assert!(blood.probe_request(None).is_none());
    }

    #[test]
    fn launch_for_path_with_probe_and_availability() {
        let registry = ServerRegistry::builtin();
        let settings = kestrel_settings::Settings::default();
        let exists = exists_from(&["/ws/build.gradle.kts", "/ws/settings.gradle.kts"]);
        let java_file = Path::new("/ws/src/main/java/aoc/day01/Day01.java");
        // Closure probe: jdtls confirmed -> jdtls plan at the
        // Gradle root.
        let plan = registry
            .launch_for_path_with_probe(java_file, &settings, &exists, &|c| c == "jdtls")
            .unwrap();
        assert_eq!(plan.command, "jdtls");
        assert_eq!(plan.root_path.as_deref(), Some(Path::new("/ws")));
        // Probe rejects everything: closure form still returns the
        // preferred candidate (spawn error will name it)…
        let plan = registry
            .launch_for_path_with_probe(java_file, &settings, &exists, &|_| false)
            .unwrap();
        assert_eq!(plan.command, "jdtls");
        // …while the availability form returns nothing to spawn.
        assert!(registry
            .launch_for_path_with_availability(java_file, &settings, &exists, &[])
            .is_none());
        let plan = registry
            .launch_for_path_with_availability(java_file, &settings, &exists, &["jdtls"])
            .unwrap();
        assert_eq!(plan.command, "jdtls");
        // Python fallback end to end through the path entry point.
        let exists = exists_from(&["/app/pyproject.toml"]);
        let plan = registry
            .launch_for_path_with_availability(
                Path::new("/app/app/mod.py"),
                &settings,
                &exists,
                &["pyright-langserver"],
            )
            .unwrap();
        assert_eq!(plan.command, "pyright-langserver");
        // Unknown extension / Blood: no plan either way.
        assert!(registry
            .launch_for_path_with_availability(
                Path::new("/ws/README.md"),
                &settings,
                &exists,
                &["jdtls"]
            )
            .is_none());
        assert!(registry
            .launch_for_path_with_probe(Path::new("/ws/main.blood"), &settings, &exists, &|_| true)
            .is_none());
    }

    #[test]
    fn initialization_options_per_server() {
        let registry = ServerRegistry::builtin();
        for language in Language::ALL {
            let definition = registry.for_language(language).unwrap();
            let plan = definition.build_launch(None, None);
            let expected = definition.initialization_options();
            if let Some(plan) = plan {
                assert_eq!(plan.initialization_options, expected, "{}", language.name());
            }
        }
        assert_eq!(
            registry
                .for_language(Language::Cpp)
                .unwrap()
                .initialization_options(),
            json!({ "clangdFileStatus": true })
        );
        assert!(registry
            .for_language(Language::Swift)
            .unwrap()
            .initialization_options()
            .is_null());
    }

    #[test]
    fn configuration_merges_section_values() {
        let registry = ServerRegistry::builtin();
        let ra = registry.for_language(Language::Rust).unwrap();
        // Whole-document form.
        let config = ra.configuration(&json!({
            "rust-analyzer": { "check": { "command": "clippy" }, "cargo": { "features": "all" } }
        }));
        assert_eq!(config["rust-analyzer"]["check"]["command"], "clippy");
        assert_eq!(config["rust-analyzer"]["cargo"]["features"], "all");
        // Bare section form.
        let config = ra.configuration(&json!({ "check": { "command": "check" } }));
        assert_eq!(config["rust-analyzer"]["check"]["command"], "check");
        // null deletes a key (settings-layer semantics).
        let config = ra.configuration(&json!({ "rust-analyzer": { "a": 1, "b": null } }));
        assert_eq!(config["rust-analyzer"], json!({ "a": 1 }));
        // A non-object section replaces wholesale.
        let config = ra.configuration(&json!({ "rust-analyzer": "off" }));
        assert_eq!(config["rust-analyzer"], "off");
        // Plan carries the merged document.
        let plan = ra
            .build_launch_with_configuration(None, None, &json!({ "check": 1 }))
            .unwrap();
        assert_eq!(plan.configuration["rust-analyzer"]["check"], 1);
    }

    #[test]
    fn jdtls_defaults_pom_root_and_configuration() {
        let registry = ServerRegistry::builtin();
        let java = registry.for_language(Language::Java).unwrap();
        assert_eq!(java.id, "jdtls");
        assert_eq!(java.command_candidates, ["jdtls"]);
        assert_eq!(java.language_ids, ["java"]);
        assert!(java.root_markers.contains(&"pom.xml"));
        assert!(java.root_markers.contains(&"build.gradle"));
        assert!(java.root_markers.contains(&"build.gradle.kts"));
        // Settings files moved to the strong tier (issue #256): they
        // must no longer be weak markers, or a nearer subproject
        // build file could still shadow the settings root.
        assert!(!java.root_markers.contains(&"settings.gradle"));
        assert!(!java.root_markers.contains(&"settings.gradle.kts"));
        assert!(java.strong_root_markers.contains(&"settings.gradle"));
        assert!(java.strong_root_markers.contains(&"settings.gradle.kts"));
        assert!(java.initialization_options().is_null());

        // Maven layout: pom.xml at the repo root, source deep below.
        let exists = exists_from(&["/ws/pom.xml"]);
        assert_eq!(
            java.detect_root(Path::new("/ws/src/main/java/aoc"), &exists),
            PathBuf::from("/ws")
        );
        // Gradle layout still resolves to the build root.
        let exists = exists_from(&["/ws/build.gradle.kts", "/ws/settings.gradle.kts"]);
        assert_eq!(
            java.detect_root(Path::new("/ws/src/main/java/aoc"), &exists),
            PathBuf::from("/ws")
        );

        // Strong-tier-only probe: a settings file anywhere above
        // hits; weak markers and misses report None (no fallback).
        let exists = exists_from(&["/ws/settings.gradle"]);
        assert_eq!(
            java.detect_strong_root(Path::new("/ws/src/main/java/aoc"), &exists),
            Some(PathBuf::from("/ws"))
        );
        let exists = exists_from(&["/ws/build.gradle", "/ws/pom.xml"]);
        assert_eq!(
            java.detect_strong_root(Path::new("/ws/src/main/java/aoc"), &exists),
            None
        );
        let exists = exists_from(&[]);
        assert_eq!(
            java.detect_strong_root(Path::new("/ws/src/main/java/aoc"), &exists),
            None
        );

        // Launch plan: jdtls command, pom root, seeded configuration.
        let settings = kestrel_settings::Settings::default();
        let exists = exists_from(&["/ws/pom.xml"]);
        let plan = registry
            .launch_for_path(
                Path::new("/ws/src/main/java/Day01.java"),
                &settings,
                &exists,
            )
            .unwrap();
        assert_eq!(plan.server_id, "jdtls");
        assert_eq!(plan.command, "jdtls");
        assert_eq!(plan.root_path.as_deref(), Some(Path::new("/ws")));
        assert_eq!(plan.language_ids, ["java"]);
        assert_eq!(plan.configuration["java"]["format"]["enabled"], true);
        assert_eq!(plan.configuration["java"]["completion"]["enabled"], true);
        assert_eq!(plan.configuration["java"]["signatureHelp"]["enabled"], true);
        assert_eq!(
            plan.configuration["java"]["configuration"]["updateBuildConfiguration"],
            "automatic"
        );
        assert_eq!(
            plan.configuration["java"]["saveActions"]["organizeImports"],
            false
        );

        // Extra configuration merges over the defaults; siblings stay.
        let plan = java
            .build_launch_with_configuration(
                None,
                None,
                &json!({ "java": { "format": { "enabled": false } } }),
            )
            .unwrap();
        assert_eq!(plan.configuration["java"]["format"]["enabled"], false);
        assert_eq!(
            plan.configuration["java"]["configuration"]["updateBuildConfiguration"],
            "automatic"
        );
        // null deletes a defaulted key (settings-layer semantics).
        let config = java.configuration(&json!({ "java": { "format": null } }));
        assert!(config["java"].get("format").is_none(), "{config}");
        assert_eq!(config["java"]["completion"]["enabled"], true);
    }

    #[test]
    fn jdtls_data_dir_appended_only_on_default_path_with_root() {
        // Issue #257: explicit -data storage under <root>/.gradle.
        let registry = ServerRegistry::builtin();
        let java = registry.for_language(Language::Java).unwrap();
        let plan = java.build_launch(None, Some(Path::new("/ws/aoc"))).unwrap();
        assert_eq!(plan.args, ["-data", "/ws/aoc/.gradle/jdtls-workspace"]);

        // No root known: nothing appended (the launcher's own
        // default applies).
        let plan = java.build_launch(None, None).unwrap();
        assert!(plan.args.is_empty(), "{plan:?}");

        // A configured command keeps its owner's verbatim arguments —
        // no -data injection.
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "java".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: None,
                    command: Some("/opt/jdtls/bin/jdtls".to_string()),
                    args: Some(vec![
                        "-configuration".to_string(),
                        "/opt/jdtls/config".to_string(),
                    ]),
                }),
            },
        );
        let plan = java
            .build_launch(
                Some(&settings.for_language("java")),
                Some(Path::new("/ws/aoc")),
            )
            .unwrap();
        assert_eq!(plan.command, "/opt/jdtls/bin/jdtls");
        assert_eq!(plan.args, ["-configuration", "/opt/jdtls/config"]);

        // Extra args without a configured command append first; a
        // user-supplied -data is honoured and not duplicated.
        let mut settings = kestrel_settings::Settings::default();
        settings.languages.insert(
            "java".to_string(),
            kestrel_settings::LanguageOverride {
                tab_width: None,
                formatter: None,
                lsp: Some(kestrel_settings::LspOverride {
                    enabled: None,
                    command: None,
                    args: Some(vec!["-data".to_string(), "/custom/data".to_string()]),
                }),
            },
        );
        let plan = java
            .build_launch(
                Some(&settings.for_language("java")),
                Some(Path::new("/ws/aoc")),
            )
            .unwrap();
        assert_eq!(plan.args, ["-data", "/custom/data"]);

        // Other servers are unaffected (no suffix configured).
        let rust = registry.for_language(Language::Rust).unwrap();
        let plan = rust.build_launch(None, Some(Path::new("/ws"))).unwrap();
        assert!(plan.args.is_empty(), "{plan:?}");
    }

    #[test]
    #[allow(deprecated)] // asserts the rootUri field is populated (see initialize_params)
    fn launch_plan_initialize_params_carry_root_and_options() {
        // Issue #257: plan root + initializationOptions reach the
        // wire through LaunchPlan::initialize_params.
        let registry = ServerRegistry::builtin();
        let java = registry.for_language(Language::Java).unwrap();
        let plan = java
            .build_launch(None, Some(Path::new("/ws/advent-of-code")))
            .unwrap();
        let params = plan.initialize_params(crate::default_client_capabilities());
        assert_eq!(
            params.root_uri.as_ref().map(|u| u.as_str()),
            Some("file:///ws/advent-of-code")
        );
        let folders = params.workspace_folders.clone().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].uri.as_str(), "file:///ws/advent-of-code");
        assert_eq!(folders[0].name, "advent-of-code");
        // jdtls takes no initializationOptions: omitted, not null.
        assert!(params.initialization_options.is_none());

        // clangd's options are forwarded verbatim.
        let clangd = registry.for_language(Language::Cpp).unwrap();
        let plan = clangd.build_launch(None, Some(Path::new("/ws"))).unwrap();
        let params = plan.initialize_params(crate::default_client_capabilities());
        assert_eq!(
            params.initialization_options,
            Some(json!({ "clangdFileStatus": true }))
        );

        // Single-file mode: no root fields at all.
        let plan = java.build_launch(None, None).unwrap();
        let params = plan.initialize_params(crate::default_client_capabilities());
        assert!(params.root_uri.is_none());
        assert!(params.workspace_folders.is_none());
    }

    #[test]
    fn gradle_settings_root_beats_nearer_subproject_build_file() {
        // Issue #256: multi-module Gradle layout — the settings file
        // at the repo root defines the build, so a subproject's
        // nearer build file must not become the jdtls workspace root.
        let registry = ServerRegistry::builtin();
        let java = registry.for_language(Language::Java).unwrap();
        let exists = exists_from(&["/ws/settings.gradle.kts", "/ws/sub/build.gradle.kts"]);
        assert_eq!(
            java.detect_root(Path::new("/ws/sub/src/main/java/aoc/day01"), &exists),
            PathBuf::from("/ws")
        );
        // The Groovy-DSL settings spelling is strong too.
        let exists = exists_from(&["/ws/settings.gradle", "/ws/sub/build.gradle"]);
        assert_eq!(
            java.detect_root(Path::new("/ws/sub/src/main/java/aoc/day01"), &exists),
            PathBuf::from("/ws")
        );
        // End to end through launch_for_path: the plan roots at /ws.
        let settings = kestrel_settings::Settings::default();
        let exists = exists_from(&["/ws/settings.gradle.kts", "/ws/sub/build.gradle.kts"]);
        let plan = registry
            .launch_for_path(
                Path::new("/ws/sub/src/main/java/aoc/day01/Day01.java"),
                &settings,
                &exists,
            )
            .unwrap();
        assert_eq!(plan.root_path.as_deref(), Some(Path::new("/ws")));
    }

    #[test]
    fn gradle_nearest_settings_wins_and_weak_tier_still_applies() {
        let registry = ServerRegistry::builtin();
        let java = registry.for_language(Language::Java).unwrap();
        // Nested independent builds: the nearest settings file above
        // the file is its root, not the outermost one.
        let exists = exists_from(&[
            "/ws/settings.gradle.kts",
            "/ws/inner/settings.gradle.kts",
            "/ws/inner/build.gradle.kts",
        ]);
        assert_eq!(
            java.detect_root(Path::new("/ws/inner/src/main/java/aoc"), &exists),
            PathBuf::from("/ws/inner")
        );
        // No settings file anywhere: the weak tier behaves as before
        // (nearest build file wins for a single-module project).
        let exists = exists_from(&["/ws/build.gradle.kts"]);
        assert_eq!(
            java.detect_root(Path::new("/ws/src/main/java/aoc"), &exists),
            PathBuf::from("/ws")
        );
        // gradlew alone still roots the project.
        let exists = exists_from(&["/ws/gradlew"]);
        assert_eq!(
            java.detect_root(Path::new("/ws/src/main/java/aoc"), &exists),
            PathBuf::from("/ws")
        );
        // A strong marker beats even a nearer .git ancestor: the
        // settings search runs before the .git fallback entirely.
        let exists = exists_from(&["/ws/settings.gradle.kts", "/ws/sub/.git"]);
        assert_eq!(
            java.detect_root(Path::new("/ws/sub/src"), &exists),
            PathBuf::from("/ws")
        );
        // Languages without a strong tier are unaffected: Rust still
        // takes the nearest Cargo.toml.
        let rust = registry.for_language(Language::Rust).unwrap();
        assert!(rust.strong_root_markers.is_empty());
        let exists = exists_from(&["/ws/Cargo.toml", "/ws/crate/Cargo.toml"]);
        assert_eq!(
            rust.detect_root(Path::new("/ws/crate/src"), &exists),
            PathBuf::from("/ws/crate")
        );
    }

    #[test]
    fn root_detection_nearest_marker_wins() {
        let exists = exists_from(&["/ws/Cargo.toml", "/ws/crate/Cargo.toml"]);
        let root = find_root(Path::new("/ws/crate/src/nested"), &["Cargo.toml"], &exists);
        assert_eq!(root, PathBuf::from("/ws/crate"));
        // The starting directory itself is checked.
        assert_eq!(
            find_root(Path::new("/ws/crate"), &["Cargo.toml"], &exists),
            PathBuf::from("/ws/crate")
        );
        // Marker at a higher level is found from deep starts.
        let exists = exists_from(&["/ws/Cargo.toml"]);
        assert_eq!(
            find_root(Path::new("/ws/a/b/c"), &["Cargo.toml"], &exists),
            PathBuf::from("/ws")
        );
    }

    #[test]
    fn root_detection_falls_back_to_git_then_start_dir() {
        let exists = exists_from(&["/repo/.git", "/ws/Cargo.toml"]);
        // Language marker beats .git even when .git is nearer:
        // /repo is not an ancestor of /ws/x, so root is /ws.
        assert_eq!(
            find_root(Path::new("/ws/x/y"), &["Cargo.toml"], &exists),
            PathBuf::from("/ws")
        );
        let exists = exists_from(&["/repo/.git"]);
        assert_eq!(
            find_root(Path::new("/repo/src/deep"), &["Cargo.toml"], &exists),
            PathBuf::from("/repo")
        );
        // Nothing anywhere: single-file mode at the starting directory.
        let exists = exists_from(&[]);
        assert_eq!(
            find_root(Path::new("/plain/dir"), &["Cargo.toml"], &exists),
            PathBuf::from("/plain/dir")
        );
        // Empty marker list still finds .git, then the start.
        let exists = exists_from(&["/r/.git"]);
        assert_eq!(
            find_root(Path::new("/r/a"), &[], &exists),
            PathBuf::from("/r")
        );
    }

    #[test]
    fn root_detection_per_language_markers() {
        let registry = ServerRegistry::builtin();
        let cases: [(Language, &str, &str); 7] = [
            (Language::Swift, "/pkg/Package.swift", "/pkg/Sources/App"),
            (Language::Rust, "/ws/Cargo.toml", "/ws/src/bin"),
            (Language::Cpp, "/build/CMakeLists.txt", "/build/src"),
            (Language::C, "/proj/Makefile", "/proj/src"),
            (Language::Python, "/app/pyproject.toml", "/app/app/mod"),
            (Language::TypeScript, "/web/tsconfig.json", "/web/src/ui"),
            (
                Language::Java,
                "/aoc/build.gradle.kts",
                "/aoc/src/main/java/aoc/day01",
            ),
        ];
        for (language, marker, start) in cases {
            let definition = registry.for_language(language).unwrap();
            let exists = exists_from(&[marker]);
            let expected = Path::new(marker).parent().unwrap().to_path_buf();
            assert_eq!(
                definition.detect_root(Path::new(start), &exists),
                expected,
                "{}",
                language.name()
            );
        }
        // clangd picks up a compilation database even in a build subdir
        // marker above the file, for both C and C++.
        for language in [Language::C, Language::Cpp] {
            let definition = registry.for_language(language).unwrap();
            let exists = exists_from(&["/s/compile_commands.json"]);
            assert_eq!(
                definition.detect_root(Path::new("/s/src/x"), &exists),
                PathBuf::from("/s")
            );
        }
    }

    #[test]
    fn root_for_file_uses_real_filesystem() {
        let dir =
            std::env::temp_dir().join(format!("kestrel-registry-test-{}", std::process::id()));
        let nested = dir.join("crate/src");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        let registry = ServerRegistry::builtin();
        let rust = registry.for_language(Language::Rust).unwrap();
        assert_eq!(rust.detect_root(&nested, &|p: &Path| p.exists()), dir);
        assert_eq!(registry.root_for_file(&nested.join("main.rs")), dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn launch_for_path_end_to_end() {
        let registry = ServerRegistry::builtin();
        let settings = kestrel_settings::Settings::default();
        let exists = exists_from(&["/ws/Cargo.toml", "/ws/crate/Cargo.toml"]);
        let plan = registry
            .launch_for_path(Path::new("/ws/crate/src/main.rs"), &settings, &exists)
            .unwrap();
        assert_eq!(plan.server_id, "rust-analyzer");
        assert_eq!(plan.command, "rust-analyzer");
        assert_eq!(plan.root_path.as_deref(), Some(Path::new("/ws/crate")));
        assert_eq!(plan.language_ids, ["rust"]);
        // Unknown extension: no plan.
        assert!(registry
            .launch_for_path(Path::new("/ws/README.md"), &settings, &exists)
            .is_none());
        // .h is C per kestrel-syntax detection; clangd serves it.
        let exists = exists_from(&["/s/CMakeLists.txt"]);
        let plan = registry
            .launch_for_path(Path::new("/s/include/lib.h"), &settings, &exists)
            .unwrap();
        assert_eq!(plan.language, Language::C);
        assert_eq!(plan.language_ids, ["c"]);
    }

    #[test]
    fn health_restart_backoff_and_give_up() {
        let t0 = Instant::now();
        let mut tracker = ServerHealthTracker::new(RestartPolicy::default());
        assert_eq!(tracker.health(), ServerHealth::Stopped);

        tracker.on_starting(t0);
        assert_eq!(tracker.health(), ServerHealth::Starting);
        tracker.on_ready(t0);
        assert_eq!(tracker.health(), ServerHealth::Ready);

        // Crash 1: restart #1 after 1s.
        let d = tracker.on_exit(t0 + Duration::from_secs(1), false);
        assert_eq!(
            d,
            RestartDecision::Restart {
                attempt: 1,
                delay: Duration::from_secs(1)
            }
        );
        assert_eq!(
            tracker.health(),
            ServerHealth::Restarting {
                attempt: 1,
                delay: Duration::from_secs(1)
            }
        );
        // Crash 2 immediately: restart #2 after 2s.
        tracker.on_starting(t0 + Duration::from_secs(2));
        let d = tracker.on_exit(t0 + Duration::from_secs(2), false);
        assert_eq!(
            d,
            RestartDecision::Restart {
                attempt: 2,
                delay: Duration::from_secs(2)
            }
        );
        // Crash 3: restart #3 after 4s (budget now spent).
        tracker.on_starting(t0 + Duration::from_secs(3));
        let d = tracker.on_exit(t0 + Duration::from_secs(3), false);
        assert_eq!(
            d,
            RestartDecision::Restart {
                attempt: 3,
                delay: Duration::from_secs(4)
            }
        );
        // Crash 4 inside the window: give up.
        tracker.on_starting(t0 + Duration::from_secs(4));
        assert_eq!(
            tracker.on_exit(t0 + Duration::from_secs(4), false),
            RestartDecision::GiveUp
        );
        assert_eq!(
            tracker.health(),
            ServerHealth::Failed {
                restarts_in_window: 3
            }
        );
        assert_eq!(tracker.total_restarts(), 3);
        assert_eq!(tracker.restarts_in_window(t0 + Duration::from_secs(5)), 3);
        // After the window slides past, the budget is available again.
        assert_eq!(tracker.restarts_in_window(t0 + Duration::from_secs(120)), 0);
    }

    #[test]
    fn health_intentional_exit_stops_and_stable_run_resets_budget() {
        let t0 = Instant::now();
        let mut tracker = ServerHealthTracker::default();
        tracker.on_starting(t0);
        assert_eq!(tracker.on_exit(t0, true), RestartDecision::Stop);
        assert_eq!(tracker.health(), ServerHealth::Stopped);
        assert_eq!(tracker.restarts_in_window(t0), 0);

        // Exhaust the budget with quick crashes.
        let mut now = t0;
        for _ in 0..3 {
            tracker.on_starting(now);
            assert!(matches!(
                tracker.on_exit(now, false),
                RestartDecision::Restart { .. }
            ));
            now += Duration::from_secs(1);
        }
        tracker.on_starting(now);
        assert_eq!(tracker.on_exit(now, false), RestartDecision::GiveUp);

        // A run that stays up past stable_after earns a fresh budget.
        let mut tracker = ServerHealthTracker::default();
        tracker.on_starting(t0);
        tracker.on_ready(t0);
        // One quick crash spends one restart…
        assert!(matches!(
            tracker.on_exit(t0 + Duration::from_secs(1), false),
            RestartDecision::Restart { attempt: 1, .. }
        ));
        let t1 = t0 + Duration::from_secs(2);
        tracker.on_starting(t1);
        tracker.on_ready(t1);
        // …but a stable run resets: next crash restarts at attempt 1.
        let d = tracker.on_exit(t1 + Duration::from_secs(61), false);
        assert_eq!(
            d,
            RestartDecision::Restart {
                attempt: 1,
                delay: Duration::from_secs(1)
            }
        );
    }

    #[test]
    fn health_zero_budget_never_restarts() {
        let policy = RestartPolicy {
            max_restarts: 0,
            ..Default::default()
        };
        let mut tracker = ServerHealthTracker::new(policy);
        let t0 = Instant::now();
        tracker.on_starting(t0);
        assert_eq!(tracker.on_exit(t0, false), RestartDecision::GiveUp);
        assert_eq!(tracker.total_restarts(), 0);
    }

    mod proptests {
        use super::*;
        use tear_pbt::prelude::*;

        /// Backoff never exceeds the cap, whatever the inputs.
        #[test]
        fn backoff_never_exceeds_cap() {
            property(
                gens::tuple((
                    gens::u64_range(0..=9_999),
                    gens::u64_range(0..=9_999),
                    gens::u32_range(0..=63),
                )),
                |_cx, (base_ms, max_ms, attempt): (u64, u64, u32)| {
                    let policy = RestartPolicy {
                        max_restarts: 3,
                        window: Duration::from_secs(60),
                        backoff_base: Duration::from_millis(base_ms),
                        backoff_max: Duration::from_millis(max_ms),
                        stable_after: Duration::from_secs(60),
                    };
                    prop_assert!(policy.backoff_delay(attempt) <= policy.backoff_max);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// With a sane policy (base <= cap) backoff is
        /// non-decreasing in the attempt and reaches the cap.
        #[test]
        fn backoff_is_monotone_and_reaches_cap() {
            property(
                gens::tuple((
                    gens::u64_range(1..=99),
                    gens::u64_range(0..=9_999),
                    gens::u32_range(0..=31),
                )),
                |_cx, (base_ms, extra_ms, max_attempt): (u64, u64, u32)| {
                    let cap_ms = base_ms + extra_ms;
                    let policy = RestartPolicy {
                        max_restarts: 3,
                        window: Duration::from_secs(60),
                        backoff_base: Duration::from_millis(base_ms),
                        backoff_max: Duration::from_millis(cap_ms),
                        stable_after: Duration::from_secs(60),
                    };
                    let mut previous = Duration::ZERO;
                    for attempt in 0..max_attempt {
                        let delay = policy.backoff_delay(attempt);
                        prop_assert!(delay >= previous);
                        prop_assert!(delay <= policy.backoff_max);
                        previous = delay;
                    }
                    prop_assert_eq!(policy.backoff_delay(40), policy.backoff_max);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// find_root always returns the start directory or one of
        /// its ancestors, and when the result carries a language
        /// marker, no nearer ancestor carried one.
        #[test]
        fn find_root_is_always_an_ancestor() {
            property(
                gens::tuple((gens::vec(gens::bool(), 4), gens::usize_range(0..=3))),
                |_cx, (marker_levels, start_depth): (Vec<bool>, usize)| {
                    // Tree: /a (level 0), /a/b (1), /a/b/c (2), /a/b/c/d (3).
                    let dirs = ["/a", "/a/b", "/a/b/c", "/a/b/c/d"];
                    let mut present: HashSet<PathBuf> = HashSet::new();
                    for (i, &has) in marker_levels.iter().enumerate() {
                        if has {
                            present.insert(PathBuf::from(dirs[i]).join("Cargo.toml"));
                        }
                    }
                    let exists = |p: &Path| present.contains(p);
                    let start = Path::new(dirs[start_depth]);
                    let root = find_root(start, &["Cargo.toml"], &exists);
                    prop_assert!(start.ancestors().any(|a| a == root.as_path()));
                    // Nearest marker wins: no directory strictly below the
                    // root (down to the start) contains the marker.
                    if present.contains(&root.join("Cargo.toml")) {
                        for ancestor in start.ancestors() {
                            prop_assert!(
                                ancestor == root.as_path()
                                    || !present.contains(&ancestor.join("Cargo.toml")),
                                "nearer marker at {ancestor:?} than root {root:?}"
                            );
                            if ancestor == root.as_path() {
                                break;
                            }
                        }
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
