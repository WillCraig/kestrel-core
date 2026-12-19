# Kestrel architecture

Kestrel is a code editor for iPad that aims to be the fastest and most complete one on the
platform. This repo, **kestrel-core**, is the platform-neutral Rust engine. The iPad app shell
lives in [WillCraig/kestrel](https://github.com/WillCraig/kestrel) and talks to this engine
over a C ABI.

## Goals

1. **Speed first.** Every feature ships with a budget and a benchmark.
2. **Real development on an iPad.** Edit locally; build, run, test and host language servers on a
   remote Mac or Linux box through `kestrel-remote`.
3. **Seven languages at launch, plus Java:** Swift, Blood, Rust, C++, C, Python, TypeScript, and Java (added for Will's Gradle-based Advent of Code repo, issue #103).
4. **Git built in:** status, diff gutter, stage, commit, branch, push/pull (SSH and HTTPS).
5. **Keyboard-first** with hardware keyboard support and an optional Vim mode; touch and Pencil friendly.
6. **MIT, App Store-shippable.** See LICENSING.md.

## The bar: best editor on iPad, period

Kestrel exists to beat every editor on iPad, not to match them:

| Competitor | What they do well | Where Kestrel must win |
|---|---|---|
| **Zed** (desktop; no iPad app) | GPU-rendered UI, SumTree rope, tree-sitter, multibuffers, remote dev | Bring Zed-class latency and remote dev *to iPad*, MIT-licensed, touch- and Pencil-native |
| **Nova** (Panic, Mac) | Polished native UI, tasks, remote servers | Native iPad editor with Nova-grade polish plus a real LSP stack and git built in |
| **Textastic** (iPad) | Fast native text editing, SFTP, broad syntax | Full LSP (completion, diagnostics, navigation), multi-cursor, Vim mode, remote build/run, git, huge-file handling |
| Code App / Runestone-based editors | Tree-sitter text view, local runtimes | Lower keystroke latency, GPU rendering, 100 MB files, a remote daemon instead of sandboxed runtimes |

Every release is judged against these on the same iPad: keystroke latency, scroll smoothness,
time to open a large file, startup time, and feature completeness. If a competitor is faster at
something, that is a bug.

### World-class requirements (not optional)

- **Accessibility:** full VoiceOver for the editor (lines, selections, diagnostics announced), Dynamic
  Type for UI chrome, Reduce Motion, a high-contrast theme variant, Full Keyboard Access.
- **Touch and Apple Pencil:** precise caret placement, selection handles with magnifier, Pencil
  tap-to-place and drag-to-select, Scribble off in code, Pencil hover preview.
- **Trackpad and mouse:** pointer interactions, I-beam cursor, momentum scrolling at 120 Hz,
  context menus, click-drag, shift-click, option-drag column select.
- **Multitasking:** Stage Manager resizable windows, multiple scenes, external display support
  (an independent editor window on the external screen), Split View and Slide Over.
- **Hardware keyboard:** every command bindable, discoverability overlay (hold Cmd), Vim mode.
- **Crash-free large files:** 100 MB+ files open without jetsam kills; a memory watchdog degrades
  features instead of crashing.

## Non-goals (for now)

- Running compilers or language servers *on the iPad* (iOS forbids spawning processes; we go remote).
  Exception: pure-Rust/WASM tooling embedded in-process may come later.
- Real-time collaboration, AI chat panels, extension marketplace, a plugin runtime.
- Android, desktop shells. (The core stays portable, but only iPadOS ships.)
- Reimplementing Zed. We take ideas, not code.

## Performance budgets

Measured on an M-series iPad; the CI bench smoke only proves benches run. A perf harness issue
tracks regression gating.

| Metric | Budget |
|---|---|
| Keystroke to pixel (p99) | < 8 ms |
| Scrolling | 120 Hz sustained (8.3 ms frame), no dropped frames on a 100k-line file |
| Open a 100 MB file to first paint | < 1 s (lazy, chunked load; highlighting can trail) |
| Open a 10 MB file, fully highlighted | < 500 ms |
| Fuzzy file finder, 100k paths, per keystroke | < 16 ms |
| Project search, 1 GB tree (remote) | first result < 200 ms |
| Incremental reparse after one edit | < 1 ms typical |
| Cold app launch to editable (startup budget) | < 400 ms; warm < 150 ms |
| Restore last session (10 tabs) | < 600 ms |
| Completion popup after trigger (local index) | < 30 ms; remote LSP results stream in |
| Memory ceiling with a 100 MB file open | < 400 MB resident, never jetsam |
| Memory per open 10 MB file | < 3x file size |

### Benchmark gate in CI

Budgets are enforced, not aspirational:

1. **Absolute budgets:** `crates/bench/budgets.toml` lists each benchmark with a max time for
   GitHub-hosted runners. CI fails if any bench exceeds its budget.
2. **Regression gate on PRs:** CI runs the criterion suite on the PR head and on `main` in the same
   job, compares them statistically, and **fails the PR on a regression over 5%** (noise-adjusted)
   for any frame-path benchmark (buffer edits, layout, display-list build, highlight update, fuzzy
   search). Results go to the job summary.
3. **On-device numbers:** keystroke-to-pixel, scroll frame time and startup are measured on a real
   iPad with os_signpost and Instruments and recorded per release; CI cannot measure these.
4. Overriding the gate needs the `bench-gate-override` label, a `bench-gate justification: <reason>`
   line in the PR body, and Will's approval. The workflow enforces label + justification; branch
   protection enforces the approval. An override is bannered in the job summary, never silent.

The gate itself is the `bench-gate` binary in `kestrel-bench` (`crates/bench/src/gate.rs`, wrapped by
`scripts/bench-gate`), driven by `.github/workflows/bench.yml` on a single `ubuntu-latest` job so
base and head are measured on the same class of runner. "Noise-adjusted" means a >5% mean move only
fails when the lower bound of the change computed from the two 95% confidence intervals is itself
over 5% *and* proven past a >25% noise-adjusted bound *and* a 1 ms/iteration absolute floor; moves that don't clear that bar are reported
as noise (mere interval non-overlap is not enough — sequential-run drift on a shared runner produces
borderline +5% point estimates with tight within-run intervals and no code change behind them, and
sub-microsecond benches drift 5–10% between runs while remaining irrelevant to the 8 ms frame
budget; the absolute budgets still catch catastrophic moves there).
New, removed, and not-yet-run benches are warnings, so budget entries can land ahead of their bench
(parallel PRs union `budgets.toml`; unknown fields and duplicate names are tolerated, strictest
budget wins). The gate runs a self-test with a deliberately slowed bench on every run
(`bench-gate --self-test`) to prove it trips. CI also still runs a bench smoke proving every bench
compiles and runs once.

## Crate map

| Crate | Role | Depends on |
|---|---|---|
| `kestrel-buffer` | Rope storage, edits, anchors, snapshots, line/UTF-16 indexing | ropey |
| `kestrel-editor` | Selections, multi-cursor, movement, undo tree, edit transactions, frame pipeline (`view`/`frame`) | buffer, syntax, text, render, theme |
| `kestrel-text` | Display columns, shaping interface, soft wrap, line layout cache | — |
| `kestrel-syntax` | Language registry, tree-sitter parse/highlight/fold/indent | buffer |
| `kestrel-lsp` | LSP client: framing, lifecycle, completion, diagnostics, navigation | lsp-types |
| `kestrel-git` | gix-based status, diff, staging, commit, branch, fetch/push | gix |
| `kestrel-remote-proto` | Remote wire protocol types and framing | serde |
| `kestrel-remote` | Daemon binary + client transport (SSH via russh, or stdio) | remote-proto |
| `kestrel-project` | Worktrees, file tree, ignore rules, file watching, local/remote fs trait | — |
| `kestrel-search` | Fuzzy matcher, file finder index, project text search | project (finder builds on the scanner's `FileTree`) |
| `kestrel-commands` | Command registry, keystroke parsing, keymap contexts, palette | — |
| `kestrel-vim` | Vim modes, motions, operators, registers | editor, commands |
| `kestrel-settings` | Settings file (JSON with comments), defaults, per-language overrides | serde |
| `kestrel-theme` | Theme model (UI colors + scope→style JSON in `assets/themes/`) and built-ins: "Kestrel Night", its WCAG-AA high-contrast variant, and light "Kestrel Day" | serde |
| `kestrel-render` | GPU-agnostic display list: rects, glyph runs, carets, quads | text, theme |
| `kestrel-tasks` | Run/build task definitions and execution (local stub, remote real) | remote-proto |
| `kestrel-terminal` | Streamed output buffer, ANSI/VT parsing, scrollback | vte |
| `kestrel-capi` | C ABI for the Swift shell (`include/kestrel.h`) | everything above |
| `kestrel-bench` | Criterion benches and the perf harness fixtures | — |

Rules: lower crates never depend on higher ones; only `kestrel-capi` knows about FFI;
nothing in core depends on UIKit, Metal or Swift.

### Filesystem abstraction (`kestrel-project::fs`)

One rooted async `Fs` trait fronts local storage, security-scoped folders and
remote hosts: `read`, `write_atomic`, `metadata`, `read_dir`, `create_dir_all`,
`rename`, `remove`, `watch`. Paths resolve under the backend root; `..` or
symlink escapes fail with `FsErrorKind::OutsideRoot`. Saves are atomic and
byte-exact (line endings never normalised; existing permissions preserved;
a read-only file refuses the save with `PermissionDenied` and is left
untouched, issue #504). Traversal through a dangling symlink component
(`..` or any further component after it) fails with `FsErrorKind::NotFound`,
matching the OS's ENOENT instead of lexically popping the link name onto a
sibling file (issue #587); paths that merely end at a dangling symlink keep
the #507/#567 behaviour.
`LocalFs` is the on-device backend (temp-file + fsync + rename; watching polls
snapshots every 25 ms until an FSEvents/inotify backend lands behind the same
API). Namespace operations (`create_dir_all`, `remove`, `rename`, and the
daemon's `FsCopy`/`FsRename`/`FsCreateDir`/`FsRemove`) fsync the affected
parent directories after succeeding, so the directory entries themselves are
crash-durable — a removed entry cannot resurrect after power loss (issue #648;
sync errors are ignored, matching `write_atomic`, since the operation has
already succeeded). `FakeFs` is a deterministic in-memory backend (logical clock, synchronous
watch events) so every behaviour is testable without touching disk. The trait
uses boxed futures and needs no async runtime; `block_on` drives it from
synchronous callers.

### Crash recovery (`kestrel-project::recovery`, issue #451)

`RecoveryStore` is the durable swap store that keeps a crash, jetsam kill or
dead battery from losing unsaved edits: one atomic file per buffer under a
recovery directory (`<id>.kestrel-recovery`, written via `Fs::write_atomic`),
holding a JSON header line (version, key, target path, saved-at time, payload
length + FNV-1a hash, caller fingerprint of the target file, and a digest over
all header fields — format 2, issue #646; format 1 entries lacking the digest
still restore when the id/key binding holds) followed by the
raw payload bytes — typically `Buffer::to_bytes()` output, so a restore is a
plain `Buffer::load`. Ids derive from the caller's key (`id_for_key`), so
re-saving a buffer overwrites its entry in place. `list()` reports each
entry's target, save time, size and whether the payload differs from the
target's current bytes (best-effort through the store's own backend; entries
whose target is unreadable there report `differs_from_target: true`, and
`prune_clean(target_path, target_bytes)` drops entries the shell has verified
against bytes it read itself). Pruning claims each victim by rename and
re-verifies it against the scan snapshot before deleting, so a concurrent
re-save is never deleted (issue #647). Corrupt or truncated entry files are skipped
by `list()` and surface as a typed `RecoveryError::Corrupt` from `restore()`
— never a panic — and caps (entry count and total payload bytes, oldest
first by per-store save sequence, not wall-clock, issue #649) are enforced on every save without ever pruning the entry just saved.
The shell owns the autosave trigger (debounced after buffer-changed events
while dirty) and the restore prompt; the C API surface is
`kestrel_recovery_save/list/restore/discard` in `kestrel-capi`.

### Project search (`kestrel-search::project`)

The ripgrep-class engine behind project search (issue #20), built on the
MIT/Unlicense `grep-searcher` / `grep-regex` / `grep-matcher` crates over the
`ignore` walker (which honours `.gitignore`/`.ignore`, hidden rules, and never
searches `.git` internals):

- **Streaming by default.** `search_streaming` runs on a background thread and
  delivers one `SearchMatch` (file, 1-based line, line text, byte ranges) at a
  time over a bounded channel, so first results render long before a huge tree
  is fully scanned — the budget is "first result < 200 ms" for a 1 GB remote
  tree. `search_with_sink` is the sequential, deterministic variant;
  `collect_matches` is a convenience collector.
- **Cooperative cancellation.** A cloneable `CancellationToken` (one atomic
  flag) stops the search at the next file boundary; cancellation is reported
  in `SearchStats`, never as an error. The bounded channel gives
  backpressure: the search thread blocks rather than buffering unbounded
  results in memory.
- **Options:** literal (fixed-string, the fast path) or regex patterns; smart /
  sensitive / insensitive case (smart uses the matcher's literal-aware
  analysis); whole-word; include/exclude globs (`*.rs` matches basenames at any
  depth, globs with `/` match root-relative paths); a result cap; symlink and
  hidden/ignore toggles. Binary files are auto-detected and skipped.
- **Replace preview, no writes.** `preview_replace` /
  `preview_replace_with_options` compute the per-file, per-line effect of a
  replacement (literal text, or `$`-template expansion for regex searches)
  without touching the filesystem. Applying replacements is a separate issue
  that consumes this model.
- **Perf:** `search/project_50k_files/*` benches in `crates/bench` (50,000-file
  generated tree) with entries in `crates/bench/budgets.toml`. Fuzz targets in
  `fuzz/` cover untrusted contents/patterns and the preview builder.

### File finder (`kestrel-search::finder`)

The Cmd-P list (issue #56): a `FinderIndex` fed by the worktree scanner's
file entries (`from_file_tree`), kept current by watcher events
(`apply`/`add`/`remove`/`rename`, directory events via
`remove_under`/`rename_under`) and by `sync_with_file_tree` after each
incremental rescan. Ranking is the fuzzy score plus a flat open-buffer
boost and an exponentially decaying recency boost (24 h default
half-life, `FinderConfig`); an empty query therefore lists files
most-recently-used first, and every hit carries the fuzzy match's
character indices for highlighting. Touch records for paths outside the
index live in a bounded history, so a file touched before its scan
finished, or deleted and recreated by an atomic save, re-enters with
its recency intact; renames move the touch state with the entry.
Updates are O(1) (dense entries + path map, swap-remove); a
per-keystroke query scores every path with the fuzzy matcher's batch
scorer (`fuzzy_batch_scores`, parallel over scoped threads) and keeps
the top-k under the combined ranking — budgeted at 16 ms over 100k
paths (`search/finder_query_*` in `crates/bench/budgets.toml`, ~5.1 ms
measured). Results are deterministic for a given index state:
combined score, then latest access, then display path.

### Settings contract (`kestrel-settings`)

Settings files are JSONC (comments and trailing commas; `crates/settings/src/jsonc.rs`
is a span-carrying parser, so every value and key knows its byte range and
line/column). Layers merge coded defaults < user < project: objects deep-merge,
scalars and arrays replace, and `null` in a higher layer clears that layer's
value, revealing the layer below. `languages.<name>` (case-insensitive) carries
per-language `tab_width`, `formatter` and `lsp` overrides. Each layer is validated
when loaded — unknown keys, wrong types and out-of-range values error with the
layer name, dotted key path and source span — and reload is atomic (a bad new
file leaves the old settings in place, reporting the effective keys that changed).
`Settings::json_schema()` emits the JSON Schema editors use to complete a
settings file.

### Command palette and default keymaps (`kestrel-commands`)

The shipped keymaps are data, not code: `assets/keymaps/default.json` (Mac
conventions for iPad hardware keyboards) and `assets/keymaps/vim.json` are
embedded with `include_str!` and loaded by `Keymap::with_defaults` /
`with_defaults_and_vim`, so the bindings the tests exercise are byte-for-byte
the bindings that ship. The default keymap covers every built-in command in
`CommandRegistry::with_defaults` with no conflicts (pinned by
`crates/commands/tests/default_keymaps.rs`); user keymaps layer on top via
the existing `Layer::User` / negative-entry machinery. Raw text input
(typing, cut/copy/paste) intentionally has no keymap command — UIKit and the
Vim engine own those keys.

The Vim layer binds only the mode-exit keys (`escape`, `ctrl-[` →
`vim.toNormalMode`) under the `vim-*` contexts (`vim-normal`,
`vim-insert`, `vim-visual`, `vim-visual-line`, `vim-visual-block`,
`vim-replace`). Plain Vim keys stay with the `kestrel-vim` engine because
counts and operator-pending sequences cannot be expressed as fixed chords.
Command chords remain live in every mode because the shell reports `editor`
alongside the active `vim-*` context; `vim.toggleMode` (`cmd-k cmd-v`) is
bound in the default layer so Vim can be switched on and off the same way.

`CommandPalette` ranks by `fuzzy_score + boost`: the shared `kestrel-search`
matcher over title/id/category/description (smart-case, with highlight
indices into the winning field), plus a recency bonus decaying with last-use
age and a capped per-use frequency bonus. Usage history round-trips through
serde `UsageRecord`s for persistence across launches.
`discoverability_entries` exports every registered command's effective
binding (category/title sorted, Mac glyphs via `display_sequence`) for the
shell's Cmd-hold overlay.
### Completion contract (`kestrel-lsp::completion`)

`CompletionSession` owns one popup's worth of state (issue #38):

- **Trigger.** A `TriggerPolicy` transcribed from the server's
  `CompletionOptions` (trigger characters, resolve provider) decides
  when typing auto-triggers; manual invocation is always available.
  The policy is built through the `CompletionOptionsProvider` trait —
  implemented for the negotiated capabilities now, and for registry
  entries (issue #41) when that lands.
- **Local re-filter.** After the single `textDocument/completion`
  request, every further keystroke re-ranks the held items locally
  with the `kestrel-search` fuzzy scorer over each item's
  `filterText` (or label): < 2 ms for 5,000 items
  (`lsp/completion_refilter_5k` bench), with matched indices computed
  only for displayed items. Servers that mark the list `isIncomplete`
  are re-asked with trigger kind 3 instead. Responses are
  generation-guarded so stale results drop.
- **Resolve + snippets.** `completionItem/resolve` runs lazily on
  selection, only when the server advertised a resolve provider.
  Snippet insert text is parsed by a total, fuzzed parser
  (`kestrel_lsp::completion::snippet`, tabstops/placeholders/choices/
  variables, mirrored indices, `$0` final stop) and expanded to plain
  text plus byte-range tabstops before insertion.

### Text layout contract (`kestrel-text::layout`)

- `Shaper::shape(line, font, size) -> LaidOutLine` is pure and object-safe.
  CoreText implements it on iOS; `MonospaceShaper` is the test/bench fallback
  (extended graphemes via `unicode-segmentation`, column widths via
  `width::grapheme_width` — the single width model also used by the wrap
  providers (`MonospaceWidth`, `ColumnWidth`, per-scalar via
  `width::char_grapheme_width`), tabs to stops). Sizes are sanitized, never panic.
- `LayoutCache` is a bounded intrusive LRU (default 512 lines) keyed by
  (content hash, font, size), returning shared `Arc<LaidOutLine>`s, with
  hit/miss/eviction stats. Hash hits are verified against the stored text
  and font, so collisions cost a reshape, never wrong glyphs.
- Coordinates: columns are char indices (matching `kestrel-buffer`), x is
  points from the line start. `x_for_column` snaps interior-cluster columns
  to the cluster start; `column_for_x` splits a cluster at its midpoint
  (ties downstream) and clamps out-of-range input. Lines are shaped without
  their terminators. Bidi/RTL visual reordering is out of scope for the
  monospace fallback; clusters are stored in increasing-x order.

### Incremental syntax contract (`kestrel-syntax::incremental`)

Typing edits flow buffer (char ranges) → `ByteEdit` (byte ranges) →
`IncrementalSession::apply_edit` (foreground: apply the tree-sitter
`InputEdit` to a clone of the head tree, invalidate the highlight cache
around the edit, emit a `ReparseJob`) → background `ReparseJob::run` /
`spawn` (own `Parser` per thread; `CancellationToken` polled via
tree-sitter's parse-progress callback plus an optional deadline;
viewport highlighted in-job) → `commit` (accepted only when newer than
the committed buffer version, stale results dropped; cache invalidated
over the reported ranges). Jobs chain onto the head tree, so rapid
typing coalesces into one cumulative edited tree. If the previous tree
contains `ERROR` nodes the reparse falls back to a full parse
(issue #128), so results always equal a fresh parse; error-free trees
always take the incremental path. Highlight invalidation is conservative
by default (whole source; the viewport refills on demand in well under
a millisecond) with exact tree-to-tree changed ranges available opt-in
(`with_exact_changed_ranges`) at O(tree) cost. `HighlightCache` keeps
sorted spans plus coverage intervals; edits drop spans touching the
edit and shift later spans by the length delta.
Terminal contract (`kestrel-terminal`): streamed PTY/exec bytes are parsed by the
`vte` state machine into a styled cell grid (SGR 16/256/truecolor, cursor motion,
erasure, scroll regions, alternate screen) with capped scrollback. Rows track
soft-wrap, so resize reflows logical lines and re-maps the cursor. LF defaults to
CRLF (captured exec output uses bare `\n`); strict LF is available via mode 20/IND.
Build panes query `file:line:col` references from grid rows for click-to-open.

### Frame pipeline (`kestrel-editor::view` + `::frame`, issue #54)

`Editor` owns the buffer, selections, undo tree `UndoTree<edit::Transaction,
SelectionSet>`, layout cache, shaper and optional `WrapMap<MonospaceWidth>`.
`Editor::handle(command)` applies text commands as one multi-cursor
`edit::Transaction` recorded in the undo tree (one handle edit = one undo
step; consecutive typing may group further), and `Editor::frame(viewport)` /
`encode_frame(viewport, out)` produce the encoded display list for the
visible rows only: background, gutter line numbers, current-line and
selection rects, glyph runs, carets. Glyph encoding clips at the
viewport text width plus one column of margin (issue #409), so a
60-row frame over 38 KiB lines is O(viewport). Shaping is likewise
bounded (issue #509): unwrapped rows shape only a prefix of the
line sized to the viewport (wrapped rows only to their segment
end), so a multi-MB single line costs one viewport of shaping, not
a glyph per char; caret/selection x stays exact inside the prefix
and clamps past it (carets past the prefix are still emitted, the
shell clips them). There is no horizontal scroll offset in the
frame API yet. Shaping is bridged here
(`text::layout::Glyph` → `render::encode::EncodedGlyph`, runs split at
highlight boundaries) so `kestrel-render` stays free of `kestrel-text`.
Highlights installed via `set_highlights` (computed on a `Buffer::snapshot`
in the background) colour glyphs when present and never block a frame;
spans straight from `kestrel-syntax` go through `set_syntax_highlights`,
which converts byte ranges to buffer chars and resolves scopes through
`kestrel-theme`.
Soft wrap, when enabled, is built once per viewport width and spliced
incrementally per edit. Damage in v1 is always the full viewport rect.
Measured keystroke → encoded frame for a 60-row viewport mid-100k-line
file: ~0.07 ms warm, ~0.4 ms cold (benches `editor/frame_*` in
`crates/bench`, budgets in `budgets.toml` at the issue's < 2 ms CI bar).

### Folding, auto-indent and brackets (`kestrel-syntax`, issue #36)

- **Folding** (`fold` module): per-language `queries/<lang>/folds.scm`
  capture `@fold` nodes (blocks, suites, lists, JSX elements);
  `Folder::fold_ranges` returns sorted, deduped multi-line
  `FoldRange`s (byte span + start/end rows; `hidden_line_range()` is
  the collapsed line span). Blood has no grammar, so
  `fold_ranges_best_effort` folds multi-line lexical bracket pairs.
- **Auto-indent** (`indent` module): `suggest_indent(source, byte_offset,
  language, options)` returns the exact string the editor newline
  hook inserts. C-family rules keep the previous line's indent, +1
  after an opener-ended line, −1 before a closer; Python adds `:` /
  `\` continuation and `else`/`elif`/`except`/`finally` dedent rules.
  It is deliberately lexical (works mid-typing on error trees);
  `suggest_indent_with_tree` is the fold-driven refinement.
  `line_indent` reindents a finished line (closer / dedent keyword).
  `Editor::set_indent_language` wires the suggestion into
  `InsertNewline` (default off = copy-indent behaviour).
- **Brackets** (`brackets` module): `BracketIndex` built lexically
  (skips strings/chars/comments/raw strings; TypeScript templates
  and regexes handled) or from tree-sitter delimiter leaves
  (`from_tree`, string/comment subtrees and template-substitution
  closers excluded; C/C++ `preproc_arg` macro bodies are lexical-only).
  `matching`/`rainbow_depth` are O(log n) binary searches; pair
  `depth` is the rainbow nesting level (0 = outermost). Angle
  brackets are never paired (comparison operators first).

### Find/replace contract (`kestrel-editor::find`)

- Search scans the rope in bounded windows (32K chars pulled via
  `Buffer::slice`), never copying the whole buffer, so find-all memory is
  one window plus the matches on files of any size (100 MB find-all
  budgets ~184 ms locally; see `crates/bench/budgets.toml`). Windows
  overlap — exactly needle-length for literals (provably equivalent to a
  whole-buffer scan), a fixed 4K-char bound for regex, whose matches
  touching a window end rescan with a doubled window.
- All offsets are char offsets. Case-insensitive literal search folds
  with Unicode lowercase and maps folded offsets back to exact original
  ranges. Regex uses the linear-time `regex` crate (`^`/`$` are line
  anchors); zero-length matches mirror `Regex::find_iter`, including
  suppression of an empty match right after a non-empty one.
- Replace-one/replace-all build a single multi-cursor `Transaction`
  (one undo step); select-all/add-next occurrences produce
  `SelectionSet`s for the same multi-cursor edit path. Regex replacement
  expansion (`$1`, `${name}`, `$$`) re-matches with one char of context
  per side so boundary-sensitive patterns expand correctly.

### LSP navigation contract (`kestrel-lsp::navigation`)

`NavigationService<T: LspRequester>` implements go-to definition /
declaration / typeDefinition / implementation, references, hover,
signature help, document/workspace symbols, and rename
(`prepareRename` + `rename`) over any request transport — the
production `LspClient`, or a fake in tests. It does not depend on the
language-server registry (#41): callers supply the transport plus the
`ServerCapabilities` negotiated at `initialize`, and features the
server did not advertise fail locally as `NavigationError::Unsupported`
(a `-32601` reply maps to the same outcome). Results are normalized
for the UI: all go-to shapes become `Vec<NavigationTarget>`, hover
becomes markdown (`HoverInfo`), and both document-symbol wire shapes
become one tree (`DocumentSymbolNode`, with a depth-first `flatten()`
for outline lists). Rename returns a `WorkspaceEditPlan`: the server's
edit validated (well-formed, non-overlapping ranges; annotation ids
resolvable — read from the wire JSON directly, because `lsp-types`'
untagged `OneOf<TextEdit, AnnotatedTextEdit>` drops `annotationId`),
with per-document edits sorted into reverse document order and the
expected document version carried for the editor to check before
applying. `default_client_capabilities()` advertises these features
(markdown-first hover/signature help, `LocationLink`, hierarchical
document symbols, `prepareRename`, versioned `documentChanges` with
resource operations); `workspace/applyEdit` is deliberately not
advertised.

## Threading model

- **Main/UI thread (Swift):** input events, calls into the core, presents frames. Never blocks on I/O.
- **Core foreground (same thread as caller):** applies edits and produces the display list for the
  visible viewport only. Must fit the 8 ms budget; no allocation-heavy work.
- **Background executor:** a small fixed thread pool (rayon or a custom executor) for parsing,
  highlighting, search, git status, file loading. Works on **immutable snapshots** of buffers
  (cheap rope clones), and results are tagged with the buffer version they came from; stale results are dropped.
- **I/O tasks:** one async runtime (tokio, current-thread or small multi-thread) for LSP pipes, the
  remote connection and file watching.
- Cross-thread communication is message passing; no locks are held across frames.

## FFI contract (core ↔ Swift)

- Plain C ABI in `kestrel-capi`; header at `crates/capi/include/kestrel.h`, generated by cbindgen
  (pinned 0.28.0, config in `cbindgen.toml`) from `crates/capi/src/lib.rs` — CI fails if it is stale.
  UniFFI may be layered on later for ergonomic, non-hot APIs.
- All handles are opaque pointers created and freed by the core (`kestrel_*_new` / `kestrel_*_free`).
- Strings cross as NUL-terminated UTF-8 in, and core-owned `(ptr, len)` slices out (`KestrelString`),
  valid until released with the explicit `kestrel_string_free` — they are copies, not views into a
  handle, so later calls on the handle do not invalidate them. Out-strings are not NUL-terminated
  and may contain interior NULs.
- Positions cross the boundary as **UTF-16 offsets** for UIKit text input (UITextInput) and as
  **char offsets** internally; the buffer keeps both indexes. `kestrel-buffer`'s index module is the
  single implementation of every conversion between char, byte, UTF-16 and `Point { line, col }`
  offsets, with `col` counted in UTF-16 code units (LSP-style). All conversions clamp out-of-range
  input instead of panicking, snap mid-character offsets down to the owning char, and run in O(log n)
  rope seeks. Line breaks are exactly LF, CRLF and CR (ropey's `cr_lines` feature — never
  `unicode_lines`, whose extra breaks would diverge from LSP positions).
- No panics cross the boundary: every exported function catches unwinds and returns a `KestrelStatus`
  error code (`Ok`/`NullHandle`/`NullString`/`InvalidUtf8`/`OutOfRange`/`Panic`/`InvalidArgument`,
  frozen discriminants). On any error an out-parameter is zeroed and the target is left unmutated.
- Frames: the shell calls `kestrel_frame(editor, first_row, row_count, width_points, out)` and
  receives a display-list blob it walks with Metal. Glyph rasterization uses CoreText on iOS
  behind a shaping trait in `kestrel-text`.
- Display-list blob (v1, `crates/render/src/encode.rs` — the rustdoc there is canonical): a flat,
  packed little-endian layout the shell walks with zero parsing allocations. A 24-byte header
  (`KDL1` magic, version `u16`, flags, primitive/damage/glyph counts, total length) is followed by
  the damage rects (`x, y, w, h` as `f32` — empty means full redraw) for partial redraw, then the
  primitives in paint order, each a 1-byte tag plus payload: rect (20 bytes), glyph run (origin,
  colour, count, then per glyph `glyph_id u32` + `dx, dy f32` relative to the run origin — ids and
  positions, never text), and caret (16 bytes). Colours pack `0xRRGGBBAA` in a little-endian `u32`.
  Payloads are unaligned by design; readers use unaligned loads. A Rust decoder exists for tests
  and rejects any non-canonical blob. Encoding a 60-line viewport frame budgets < 0.5 ms
  (`crates/bench/budgets.toml`).
- Editor-owned folds (issue #741, `docs/vim-folds.md` §10): core owns fold state, hides folded
  lines, and makes Vim/editor motions fold-aware; the shell draws the encoded blob verbatim.
  `Viewport::first_row` is a composed display-row index (fold filter, then wrap), identical to the
  old meaning when nothing is folded; `kestrel_frame` still emits the `KDL1` v1 blob verbatim (no
  wire-protocol change, no new tags — a closed fold's header row carries a background rect and an
  ASCII placeholder suffix). Additive metadata outside the blob: `kestrel_editor_frame_info`
  returns the last frame's `FrameInfo` JSON (`first_row`, `row_count`, `total_display_rows`,
  `total_logical_lines`, `first_logical_line`, `last_logical_line`, `anchored_first_row`, and
  viewport-sized `rows` of `{display_row, logical_line, fold}` where `fold` is null or
  `{hidden_lines, level, end_line}`; pre-frame zeros/null/empty),
  `kestrel_editor_display_row_count` / `kestrel_editor_logical_line_for_display_row` /
  `kestrel_editor_display_row_for_logical_line` map between composed display rows and logical
  lines (taking the frame's full `width_points`, gutter included; hidden lines map to their fold
  header), `kestrel_editor_fold_action` (FoldAction spellings, optional count) and
  `kestrel_editor_set_fold_ranges` (row pairs; count 0 clears back to syntax folds) are additive
  programmatic escape hatches, and `kestrel_editor_set_selection_line_col` keeps logical-line
  semantics while revealing its line. `kestrel_editor_vim_set_viewport_top` stays logical-line
  based. `z…` commands still emit additive `{kind:"fold", action, line, count}` effects.
  Versioning/compatibility: `KDL1` stays version 1 with no primitive/field reorder or removal; all
  new C functions are additive and no existing C signature changes; `FrameInfo` JSON keys keep
  their names/order/meaning with future fields additive only; `crates/capi/include/kestrel.h` is
  regenerated with cbindgen 0.28. The old shell pin keeps receiving valid blobs (it renders the
  header + suffix), but while a fold is closed its scrollbar extent and click mapping are
  approximate, and after a fold changes above the viewport its scroll position can jump until the
  shell adopts `FrameInfo` / `anchored_first_row` and passes `width_points` to the mapping queries
  (shell slice S).
- Callbacks (async results, diagnostics, terminal output) are delivered by the shell polling an
  event queue once per frame — no Swift closures called from background Rust threads.
- Editor surface (`crates/capi/src/editor.rs`, issue #57): `kestrel_editor_open`/`close` own an
  `Editor` on the shell's thread; `kestrel_editor_handle_command` takes a `KestrelCommand`
  discriminant as `i32` (unknown codes report `InvalidArgument`, never UB) plus the text argument
  for insert/paste, and `kestrel_editor_insert_text` is its typing shortcut. Language auto-indent for
  `InsertNewline` is enabled with `kestrel_editor_set_indent_language` (stable language
  codes 0–8, `-1` clears) or `..._set_indent_options` (tab unit vs language default;
  issue #343) — without one of these, Enter only copies the current line's indent. IME composition is
  `kestrel_editor_set_marked_text` (UTF-16 location/length; an active composition is replaced
  wholesale, empty text clears it) + `kestrel_editor_commit_marked_text`; any explicit command,
  selection set, or close ends a composition with its text kept. Selections cross as single
  UTF-16 anchor/head pairs (`kestrel_editor_set_selection_utf16` / `..._selection_utf16`).
  Task-problem coordinates (1-based line, 1-based char column — the units `Problem.col`
  carries, #512) cross via `kestrel_editor_offset_utf16_for_line_col` /
  `kestrel_editor_set_selection_line_col` (clamped like the buffer index; `col <= 1` is the
  line start), so jump-to-error needs no whole-text fetch or shell-side column math. The
  reverse direction (#663) is `kestrel_editor_line_col_for_offset_utf16` — same units, so the
  pair round-trips — which covers the status-bar Ln/Col readout and the caret line
  `kestrel_tasks_run_plan_json` takes, again with no whole-text fetch.
  `kestrel_frame(editor, first_row, row_count, width_points, out)` returns the KDL1 blob above as
  a core-owned byte string via the editor's reused encode buffer (one copy out). The event queue
  is polled with `kestrel_editor_next_event` (`NoEvent` = drained): buffer-changed events are
  queued by the editor on any text change, and the `Diagnostic` / `TaskOutput` / `GitStatus`
  kinds carry per-kind `value`/`code`/`line`/`column_utf16` fields plus a core-owned `message`
  (severity / stream+exit code / status code + path) from crate-side producer helpers. The queue
  caps at 1024 events (oldest dropped) and closing an editor frees unconsumed messages.
  Task/LSP producers landed with #206: `push_problems` resolves each `Problem`'s
  as-written path against the workspace root + known files into the event's
  trailing `path` field (appended pre-release), converts 1-based line/col to
  0-based line + UTF-16 column (measured against the resolved file's buffer
  when supplied), maps Error/Warning/Note → 1/2/3, and queues location-less
  problems at line/col 0; `push_response`/`push_run_summary` stream daemon
  `Output` chunks and the exit notification as `TaskOutput` events. From the
  shell, runner problems reach the queue via `kestrel_editor_push_problems_json`
  (issue #514; column measurement uses this editor's buffer when the resolved
  path matches its filename, else the char-column fallback). Bare stack-frame
  filenames (`Day15.java:23`, Gradle JUnit lines) resolve against the editor's
  own filename first, then the shell-supplied list of
  `kestrel_editor_push_problems_json_known` (issue #594; same known-paths
  shape as the run-plan export). The filename is
  editor-owned (`kestrel_editor_set_filename`, issue #662 — the Vim export
  shares the same store): settable with Vim off, applied to the bridge when
  Vim is enabled, and survives Vim toggles, so open order never matters.
  File bytes cross length-prefixed (issue #342): `kestrel_editor_open_bytes` loads through
  `Buffer::load` (BOM/UTF-16/CRLF detection, interior NULs intact), `kestrel_editor_save_bytes`
  returns `Buffer::to_bytes` in the original encoding for save/save-as, and
  `kestrel_editor_replace_bytes` reseeds an open editor after an external edit (selections
  clamped, undo reset, `BufferChanged` iff the text changed).
  Dirty tracking + external-change classification (issue #450, `kestrel-editor::dirty`):
  an editor captures a saved fingerprint (streaming FNV-1a hash + byte length of
  `Buffer::to_bytes`, plus the buffer version) at construction, `mark_saved()` and
  reseed; `kestrel_editor_is_dirty` compares by version fast-path (O(1)) and hash
  fallback (cached per version), so undo back to the exact saved content reads clean
  and Vim-bridge edits count like typed ones. `kestrel_editor_check_external(ed,
  disk_bytes, len, out)` classifies on-disk bytes against saved + live fingerprints —
  `KestrelExternalChange` Unchanged / ExternalOnly (safe reload) / LocalOnly / Conflict
  (shell prompts; core never merges) / Deleted (null `disk_bytes`) — encoding/BOM
  agnostic.   `kestrel_editor_mark_saved` records the saved state after the shell writes
  `save_bytes` output itself; while a capture is pending it only adopts when the live
  buffer still matches the captured content, so an edit landing during the shell's
  asynchronous write stays dirty instead of reading falsely clean (issue #642).
  Atomic save + load info (issue #452):
  `kestrel_editor_save_to_path(ed, path)` serializes via `Buffer::to_bytes` and writes
  through `LocalFs::write_atomic` rooted at the parent directory (temp + fsync + rename,
  permissions preserved; a live final-component symlink is written through to its target,
  issue #652), then marks saved; failures are
  the append-only `KestrelStatus::IoError` (12, after recovery's `Corrupt` 11) and leave
  the dirty state unchanged.
  `kestrel_editor_load_info(ed, out_json)` exports `LoadMetadata` as JSON (`encoding`
  utf8/utf16le/utf16be/utf32le/utf32be, `had_bom`, `replacement_count`, `encoding_low_confidence`,
  live-text `line_ending`, `source_bytes`, `is_large_file`) so the shell can warn when a
  save would bake in lossy decoding.
  Syntax highlighting crosses the same boundary (issue #329):
  `kestrel_editor_set_language(ed, language)` accepts a path, extension, or
  display name for any builtin-registry grammar (Java first; bare
  JSON/Markdown/Blood names have no grammar and report `InvalidArgument` with
  prior highlights untouched). Clearing to plain text (issue #469) is explicit:
  an empty/`"none"`/`"text"`/`"plain-text"` designator, or a path/dotted file
  designator with no grammar (`inputs/day15.txt`), clears the installed
  language/highlights and indent language and reports `Ok`, so the shell can
  call it unconditionally on open-file; highlighting is lazy and incremental against Kestrel Night
  (issue #407): the first frame after install (or after a reseed) parses
  once and colours the viewport ± margin, edits byte-diff against the
  newest issued source for one incremental reparse, and scrolls
  re-highlight from the cached tree — no frame re-highlights the whole
  document. Since #411 that reparse runs on a background job
  (`ReparseJob::spawn`, one in flight plus one coalesced stash):
  frames poll for its result and meanwhile serve the spans installed
  at issue time with the edited region invalidated, so highlighted
  typing never waits on a reparse either (closing/reseeding cancels
  the job's token). It also enables language-aware newline indent. `kestrel_editor_set_highlights(ed, spans, count)` installs manual
  byte-range `KestrelHighlightSpan`s (packed `0xRRGGBBAA`, converted to
  chars in core; empty/reversed/stale spans dropped). Either install
  replaces the other; `kestrel_frame` glyph runs then carry the colours.
  In-file find/replace crosses the same boundary (issue #468):
  `kestrel_editor_find_next` / `..._find_prev` step the selection to
  the next/previous match of the pattern (searched from the primary
  selection's head/start, wrapping when asked) and report its
  UTF-16 range, `kestrel_editor_find_count` counts matches without
  moving anything, and `kestrel_editor_replace_next` /
  `..._replace_all` replace through the editor's transaction
  recording — one undo step for the whole replace, undo restoring
  the pre-replace selections — queueing `BufferChanged` exactly
  when the text changed. `KestrelFindOptions` carries the
  case-sensitive / whole-word / regex flags; an empty pattern or an
  uncompilable regex reports the appended `InvalidPattern` status
  and mutates nothing.

## Remote protocol

The iPad cannot spawn processes, so builds, runs, tests, language servers and terminals execute on
a host running **`kestrel-remote`** (macOS or Linux).

- **Transport:** SSH (russh) to the host, which launches `kestrel-remote --stdio`; or a direct TCP+TLS
  socket for LAN use later. Auth via SSH keys stored in the iPad Keychain.
- **Framing:** 4-byte big-endian length + JSON (`kestrel-remote-proto`). A binary encoding (e.g.
  postcard) can replace JSON behind the same framing once the schema settles.
- **Handshake:** client sends `Hello { protocol, version, capabilities }`; daemon replies
  `Pong { protocol, version, capabilities }` with the negotiated major and the intersection of both
  capability sets, or a terminal `Error { code: unsupported_protocol }`. Major-version mismatch aborts
  with a clear message. Negotiation rules (major-only, no silent downgrade, additive fields within a
  major, capabilities gate features) are documented on the `kestrel-remote-proto` crate.
- **Multiplexing:** every message carries a request `id`; streamed responses (`Output`, `PtyOutput`,
  `LspData`, watch/search events) reference the opening request's id and end with exactly one terminal
  `Exit` or `Error` for that id. Cancellation via `Cancel { id, target }` (acked under its own id; the
  target stream ends `Error { code: cancelled }`). When the connection itself dies no further
  frames can arrive: the shell (which owns the socket) reports the loss and the core terminates
  locally — `kestrel_remote_connection_lost` synthesizes one terminal `Error { code: io }` per
  pending id and clears the pending set, and `TaskRunner::connection_lost` /
  `kestrel_task_runner_connection_lost` finishes an in-flight run as `Failed(Io)` (issues #401/#402),
  so iPad sleep mid-run never leaves a spinner or a wedged runner.
- **Exec semantics:** `Exec` carries `program`, `args`, optional `cwd`, and `env` entries layered
  over the daemon's inherited environment. Output streams as tagged `Output` frames (byte order
  preserved per stream), ending with `Exit { code }` — a child killed by a signal reports
  `128 + signo` — or `Error` (`io` when the program cannot be started, `cancelled` when aborted via
  `Cancel`). Execs run concurrently and never block each other; when the client's pipe closes (EOF)
  the daemon kills all running children before exiting.
- **Capabilities:** `Exec` (run/build/test), `Pty` (interactive terminal), `Lsp` (spawn and pipe a
  language server; LSP JSON flows inside frames), `Fs` (read/write/list/stat/watch for remote projects),
  `Search` (ripgrep-style search executed on the host), and — protocol v2 (issue #515) — `FsMutate`
  (server-side copy/rename/create-dir/remove; requires negotiated protocol ≥ 2 as well, so v1
  sessions carry exactly the v1 message set). Golden JSON fixtures and the `decode()` fuzz targets
  live in `kestrel-remote-proto` / `fuzz/`.
- **Security:** the daemon only runs as the SSH user, never listens on a public port by default, and
  `--root` restricts `Exec`/`PtyOpen`/`LspSpawn` cwd and `Fs`/`Search` paths to configured roots (issue #102;
  see the runner runbook below).
- **PTY sessions (`crates/remote/src/pty.rs`):** `PtyOpen` allocates a real PTY (portable-pty, MIT)
  and spawns the command — the user's shell when `command` is `None` — with the request's `cwd`/`env`
  layered over the inherited environment (`TERM=xterm-256color` when unset). Output is decoded with an
  incremental lossy UTF-8 decoder (split characters held across reads; concatenated frames always equal
  one-shot `String::from_utf8_lossy`) and batched into frames of up to 16 KiB with a 2 ms coalescing
  window. Every queue between the child and the wire is bounded, so a slow client backpressures the
  child itself instead of growing daemon memory; input is a bounded per-session queue that fails fast
  rather than blocking the control loop (v1 has no input-credit message). `PtyClose`/daemon shutdown
  terminate the child (SIGHUP, then SIGKILL) and still end the stream with `Exit`; `Cancel` ends it
  with `Error { code: cancelled }`. Signal-killed children report `128 + signo`.

### SSH client and daemon bootstrap (`kestrel-remote`, `client` module)

- **No `ssh` subprocess:** the client is pure-Rust russh, so it runs inside the iOS sandbox.
  Public-key auth (Ed25519/RSA/ECDSA) with keys loaded from the Keychain by the shell.
- **Host keys:** verified against `known_hosts` before auth. Unknown keys go to a callback
  (the app's confirmation prompt; trust-on-first-use only if accepted, then learned).
  A *changed* key is a hard error with the presented fingerprint, never auto-trusted.
- **Bootstrap:** `uname -sm` picks the matching shipped daemon binary; `kestrel-remote --version`
  on the host decides whether it is uploaded (streamed to a `.tmp` path, `chmod 755`, atomic
  `mv` into `~/.kestrel/bin/kestrel-remote`) or reused. The daemon is then started with `--stdio`
  and the `Hello`/`Pong` protocol negotiation is checked before the framed channel is handed out.
- **Reconnect:** exponential backoff with jitter (`client::connect_with_backoff`); all remote
  features multiplex over the one framed `DaemonChannel`.
- **Deadlines and bounded one-shots (issue #405):** the streaming `send`/`recv`/`call`/
  `exec` entry points keep their unbounded semantics for features that legitimately stream,
  but every one-shot leg has a caller-chosen deadline variant (`DaemonChannel::send_timeout`/
  `recv_timeout`/`call_timeout`/`hello_timeout`, `SshConnection::open_session_timeout`,
  `exec_with_limits`, `upload_with_limits`; `Duration::ZERO` disables, matching the connect
  timeout). Expiry fails with `Error::DeadlineExceeded` naming the stalled operation and
  timeout — never a hang until TCP expiry on a half-open connection. `SshConnection::exec`
  buffers at most `DEFAULT_MAX_EXEC_OUTPUT_BYTES` (1 MiB) per stream by default
  (`Error::OutputTooLarge` past the cap, channel dropped) under an `ExecLimits` value, and
  `exec_streaming` hands chunks to a sink without buffering at all. Upload stderr retained
  for errors is tail-bounded, and `connect_with_backoff(.., 0)` is `Error::InvalidArgument`
  (a caller bug), not a network `Timeout`.

### Task execution and problem matchers (`kestrel-tasks::run` / `::problems`, issue #50)

- **`TaskRunner` is a pure state machine** (no I/O, injected clock, like
  `RunCapture`/`RunOnSave`): it turns an `ExpandedTask` or a `RunPlan`/`RunConfig`
  step into a wire `Request::Exec` (cwd resolved against the workspace root, env
  layered, puzzle-input stdin attached), consumes streamed `Response::Output`
  frames, and reports `Consumed` / `Next` (compile step succeeded — start the
  run step) / `Finished(RunSummary)`. `cancel()` issues `Request::Cancel` for the
  active id; `rerun_last()` re-issues the last task/plan with a fresh id. The
  shell owns the connection and the send/feed loop. The C API mirrors the whole
  Cmd-R path (issue #513): `kestrel_tasks_run_plan_json` builds the plan for the
  active file (`project_plan` preferred — `./gradlew run -Pday=<N>` for a Gradle
  AoC tree — else the single-file plan, with `inputs/dayNN.txt` resolution;
  existence comes from shell-supplied known paths for remote trees, or a real
  filesystem probe when none are given) and `kestrel_task_runner_start_plan`
  starts it with the puzzle-input stdin the shell read. New-day creation is
  exported too (issue #682): `kestrel_tasks_aoc_day_json(root, day)` returns
  the conventional `src/main/java/DayNN.java` + `inputs/dayNN.txt` paths
  (`day_paths`) and the matching `DayNN.java` skeleton (`java_day_template`:
  reads `inputs/dayNN.txt` by default, `part1`/`part2` stubs), so the shell
  writes both files instead of re-deriving the layout.
- **`ProblemParser` turns streamed output into `Problem`s** (`file:line:col`,
  severity, rustc/tsc/clang codes, context lines) with auto-detecting matchers
  for cargo/rustc (incl. `panicked at` test failures; `could not compile`
  summaries suppressed), swiftc/xcodebuild, clang/gcc (incl. `fatal error:` and
  location-less linker failures), tsc (paren, dash and `--pretty` block forms),
  Python tracebacks (anchored at the innermost frame; pytest colon lines), and
  javac/Gradle (incl. runtime stack traces anchored at the throw site).
  `ProblemParser::for_program` restricts the set per task program.
- **Streaming invariant:** feeding output in any chunk split (mid-line,
  mid-escape) yields exactly the one-shot `parse_problems` result; ANSI is
  stripped per completed line and CR-progress rewrites keep the final segment.
  The parser is fuzzed (`problem_match` target) and bench-gated
  (`tasks/parse_problems_recorded_256kib`, `tasks/feed_problems_streaming_256kib`
  in `crates/bench/budgets.toml`); the terminal grid's own clickable-link
  detection remains the fallback for free-form output.
- **Structured test results (`kestrel-tasks::test_results`, issue #316):**
  `parse_junit_xml` (hand-rolled, total: malformed reports are a typed
  `JUnitXmlError`, fuzzed `junit_xml` target) turns
  `build/test-results/test/TEST-*.xml` into per-suite `TestResult`s
  (passed/failed/error/skipped, duration, failure message/type/stack
  anchored at the first non-framework frame), and
  `parse_gradle_console_tests` reads the same shape off
  `Class > method() PASSED|FAILED|SKIPPED` console events, enriching
  `FAILED` lines from the printed exception/frames. Failing results
  convert to the same `Problem`s the console matcher emits, so the
  test list and problems panel agree. Bench-gated
  (`tasks/parse_junit_xml_200_cases`, `tasks/parse_gradle_console_200_cases`).
- **End to end:** the daemon side is `ExecManager` (issue #15, PR #76) behind
  the negotiated `exec` capability; a full remote build is
  `Hello` → `Exec` (compile) → `Output`… → `Exit 0` → `Exec` (run) → `Exit`,
  with problems accumulated across both steps into one `RunSummary`.

### Mac/Linux runner runbook (`kestrel-remote`)

How to put the daemon on a Mac or Linux host and point the iPad at it — the setup behind a
live session (e.g. Advent of Code over SSH). The daemon is a per-session `--stdio` process:
there is no systemd/launchd unit and no listening port to manage.

1. **Build and install the binary for the host.** The client picks the candidate matching
   `uname -sm` exactly (`client::host::HostInfo::target_triple`: `Darwin arm64` →
   `aarch64-apple-darwin`, `Linux x86_64` → `x86_64-unknown-linux-gnu`, …). Either build on
   the host or cross-build, then copy it into place:

   ```sh
   cargo build --release -p kestrel-remote --locked            # on the host, or --target <triple>
   mkdir -p ~/.kestrel/bin
   cp target/release/kestrel-remote ~/.kestrel/bin/kestrel-remote
   chmod 755 ~/.kestrel/bin/kestrel-remote
   ```

   You normally never do this by hand: at connect time the client runs
   `~/.kestrel/bin/kestrel-remote --version`, and uploads the matching shipped binary
   (`.tmp` + `chmod 755` + atomic rename) whenever the reported version differs. Manual
   install is for a first setup without the app, or for debugging a stuck host.

2. **Check version pairing.** `kestrel-remote --version` prints `kestrel-remote <version>`
   (the workspace `CARGO_PKG_VERSION`). It must equal the engine version inside the app's
   XCFramework — that string is also the `Pong.version`. The protocol major is negotiated
   separately in `Hello`/`Pong` (`PROTOCOL_VERSION = 2` since issue #515; supported range
   `1..=2`): a v1 app build negotiates protocol 1 against a v2 daemon and keeps working
   with the v1 message set, while a major outside the range aborts the handshake with
   `unsupported_protocol`, never a silent downgrade — rebuild/re-upload the daemon so both
   match the app build (the bootstrap already re-uploads on version-string mismatch).

3. **Launch it the way the client does.** Over SSH the bootstrap execs exactly:

   ```sh
   ~/.kestrel/bin/kestrel-remote --stdio --root ~/work/advent-of-code --root ~/work/shared
   ```

   i.e. `<bin> --stdio` plus one shell-quoted `--root <dir>` per configured root
   (`client::bootstrap::daemon_start_command`, from `BootstrapConfig.roots`). By hand, the
   equivalent smoke tests are `ssh you@mac '~/.kestrel/bin/kestrel-remote --version'` and
   `... --help`; a bare `--stdio` session speaks the framed negotiated protocol (v2 when
   the client asks for it, v1 otherwise) on stdout (stderr stays free for diagnostics)
   until the SSH session closes, then exits.

4. **Configure roots.** `--root <dir>` is repeatable; this is the containment boundary:

   - Roots must exist and be directories at startup — a typo exits `2` with the offending
     path on stderr before serving anything. A leading `~/` expands to `$HOME`; roots are
     canonicalized (symlinks resolved) once at startup.
   - A relative `Exec`/`PtyOpen` cwd or `Fs`/`Search` path resolves against the **first**
     root; a missing cwd means the first root.
   - An absolute (or escaping `..`) path outside **every** root is refused with a terminal
     `Error { code: forbidden }` and nothing is spawned, opened, read or written.
   - With no `--root` at all, process cwds (`Exec`/`PtyOpen`/`LspSpawn`) are unrestricted
     and `Fs`/`Search` are confined to the daemon's working directory (the #49 default);
     the daemon prints a stderr warning saying so. Fine on a single-user box over SSH, but
     pass `--root`s for any host you share — they then confine every path kind above.

   Containment is a routing boundary, not a sandbox: `Exec` program/arguments are arbitrary
   and run as the SSH user (that is the point of a build runner), so the check stops a
   misrouted client from working in the wrong tree; it does not confine a malicious one.
   Startup prints the effective roots (or the no-root warning) on stderr, and
   `kestrel-remote --help` documents the flags and exit codes (`0` ok/help/version,
   `2` usage/configuration, `1` runtime failure).

### Remote filesystem, watch and search (`kestrel-remote::fs`, issue #49)

- **Daemon (`DaemonFs`):** answers `FsRead`/`FsWrite`/`FsList`/`FsStat`, watches and
  `Search` (protocol v1), plus — since protocol v2 (issue #515) — the server-side
  mutations `FsCopy`/`FsRename`/`FsCreateDir`/`FsRemove` (`Ack` on success; precise
  `already_exists`/`permission_denied` codes, which only v2 sessions can receive). The
  binary takes repeatable `--root <path>` flags (default:
  the current directory). Every client path is resolved against those canonical roots —
  containment is decided on the canonical form of the longest existing ancestor, so
  symlink escapes are refused (`Forbidden`) while alias prefixes (`/var` → `/private/var`)
  still resolve, and traversal through a dangling symlink or a symlinked file refuses
  `NotFound` (#670/#704); the lexical form is returned so paths round-trip through the client.
  `Fs*`/`Search` requests whose capability the `Hello` handshake did not negotiate are
  refused `Forbidden` before dispatch. `Cancel` ends a watch (terminal `Cancelled`) or
  cancels a search; the `Ack` still goes out under Cancel's own id.
- **Watching:** one `notify` watcher per subscription (inotify/FSEvents/…). Events are
  translated to `Created`/`Modified`/`Removed`/`Renamed` (a rename crossing the watched
  tree degrades to `Removed`/`Created`), access noise and the daemon's own atomic-save
  temp files are dropped, and events stream over the same bounded channel as PTY output.
  The watched path must exist at registration. Protocol v1 has no watch ack, so the
  client's `watch()` confirms registration with one barrier `FsStat` round trip on the
  same ordered channel before returning.
- **Search:** delegated to the `kestrel-search` engine on the host (literal/regex, case,
  one glob, result cap); hits stream as `SearchResult` frames from a worker thread and
  the stream ends with exactly one `Exit` or `Error`.
- **Client (`RemoteFs`):** implements `kestrel-project::fs::Fs` over a blocking
  `RemoteLink`; `PipeLink` demultiplexes one inbound stream by request id (the trait's
  futures are runtime-agnostic, so the transport must be blocking — the SSH client will
  bridge its async channel accordingly). `in_process_link` wires a `DaemonFs` to a
  `PipeLink` over in-memory pipes for embedding/tests; the binary test
  (`daemon_stdio_fs.rs`) drives the same client over real stdio pipes.
- **Protocol-v2 mutations (issue #515):** `create_dir_all`/`rename`/`remove` on
  `RemoteFs` now ride `FsCreateDir` (`all` = `mkdir -p`), `FsRename` and `FsRemove`, and
  `RemoteFs::copy` (not in the `Fs` trait) rides `FsCopy` — a byte-exact, binary-safe,
  server-side file copy so the AoC "new day" template duplication never ships the file to
  the iPad and back. The four operations are double-gated: negotiated protocol ≥ 2 *and*
  the `FsMutate` capability (the daemon never advertises `FsMutate` on a protocol-1
  negotiation, and its dispatch loop refuses v2 frames on a v1-negotiated session with
  `unsupported_protocol` before any handler runs; the C-API builders mirror the gate from
  the fed `Pong`). Copy is files-only (directory sources refused); rename/copy refuse an
  existing destination with `already_exists` unless `overwrite` is set, then follow the
  usual kind rules (file over file, directory over an *empty* directory). Both paths of
  copy/rename are root-confined. Remaining v1 limit: file *contents* are still text
  (non-UTF-8 fails with `InvalidData`); `FsStat` does not follow symlinks; `RemoteFs::metadata`
  bridges that with one list probe to honour the trait's followed-symlinks contract.

### Language servers over the remote protocol (`kestrel-remote::lsp`, `kestrel-lsp::remote`)

- **Daemon (`LspManager`):** `LspSpawn` starts the server process on the host (`LspSpawned`, or a
  terminal `Error`); its stdout streams back as `LspData` frames per read (no batching window —
  every hover pays no coalescing delay) and the stream ends with exactly one `Exit` (signal deaths
  as `128 + signo`) or `Error{cancelled}` for `Cancel`. `LspClose`/shutdown closes the server's
  stdin first and escalates to kill after a grace period. Every hop is a bounded queue, so a slow
  client backpressures the server itself; server stderr is drained and discarded (protocol v1 has
  no channel for it). The daemon never parses the LSP inside the pipe.
- **Client (`RemoteLspTransport`):** an `AsyncRead` + `AsyncWrite` byte pipe over the
  `RemoteLspChannel` seam (per-session demux adapter in production, in-memory in tests), so
  `kestrel-lsp`'s `LspClient` runs unchanged over a remote server. `connect` performs the
  `LspSpawn`/`LspSpawned` handshake; a pump task moves `LspData` both ways; dropping the transport
  drains queued writes, then sends `LspClose`. Because protocol v1 `LspData` is a JSON string, the
  writer holds incomplete UTF-8 characters across chunks (`Utf8ChunkEncoder`) instead of mangling
  split characters.
- **Path/URI mapping (`UriMapping`):** optional, inside the transport. Outbound frames are
  re-framed with URIs under the client root rewritten to the remote root (and `rootPath` paths),
  inbound frames rewritten back, so the editor keeps its own view of the workspace while the server
  operates on host paths. Malformed frames pass through
  untouched (fail-open); with no mapping configured the pipe is byte-transparent.

## Language support matrix

| Language | Grammar (planned) | LSP server (runs remotely) | Build/run task |
|---|---|---|---|
| Swift | tree-sitter-swift 0.7 (alex-pinkus, MIT) — wired, hand-written query | sourcekit-lsp | `swift build` / `swift run` / xcodebuild |
| Blood | *none yet* — compiler not public; lexer fallback highlighter wired (`docs/blood.md`) | TBD (blood-lang.org) | TBD |
| Rust | tree-sitter-rust (MIT) | rust-analyzer | `cargo build/run/test` |
| C++ | tree-sitter-cpp 0.23 (MIT) — wired, hand-written query | clangd | CMake / make / custom |
| C | tree-sitter-c 0.24 (MIT) — wired, hand-written query | clangd | make / custom |
| Python | tree-sitter-python 0.25 (MIT) — wired, hand-written query | pyright or basedpyright / pylsp | `python` / `pytest` |
| TypeScript | tree-sitter-typescript 0.23 (MIT) — wired for `.ts` and TSX (`.tsx`) with hand-written queries | typescript-language-server | `node` / `bun` / `npm run` |
| Java | tree-sitter-java 0.23 (MIT) — wired, hand-written query | Eclipse JDT LS (`jdtls`) | Gradle (`./gradlew build/run/test`) |

Blood: when Kit Langton publishes the compiler, add a grammar (ours or upstream, permissive only) and
an LSP entry. Until then the registry returns `GrammarStatus::AwaitingUpstream`.

### Language-server registry (`kestrel-lsp::registry`)

`ServerRegistry::builtin()` is the single source of truth for launching servers remotely: one
definition per launch language (C and C++ share `clangd`; Python prefers `basedpyright-langserver`,
falling back to `pyright-langserver`; Blood is an unavailable TBD slot whose launch plan is `None`).
A definition carries command candidates, default args (`--stdio` where the server needs it), root
markers, `initializationOptions`, and its `workspace/configuration` section. Root detection walks
from the file's directory to the nearest marker ancestor, then the nearest `.git` ancestor, then
the starting directory (single-file mode); the existence probe is injected so the same walk runs
against the remote filesystem. The capi launch-plan exports pass a real-filesystem probe for
absolute paths when no root is given (issue #361); paths absent locally fall back to the parent
directory. A definition may carry strong root markers searched over the whole
chain first (Java's `settings.gradle(.kts)`, issue #256): the nearest strong-marker ancestor wins
even over a nearer weak marker, so a subproject `build.gradle.kts` never shadows the Gradle
settings root jdtls must import. Default launch paths may append a deterministic workspace-storage
arg from a per-definition suffix (jdtls `-data <root>/.gradle/jdtls-workspace`, issue #257;
configured commands stay verbatim). `LaunchPlan::initialize_params` turns a plan into wire
`initialize` params (root URI/folders + initialization options), and the bundled
`SessionHandler` answers `workspace/configuration` from the plan, acks progress-capability
registration, and routes `publishDiagnostics` into `DiagnosticsStore` against buffers supplied
by the shell — the production handler wiring for a remote jdtls session. Launch plans take `kestrel-settings` per-language overrides: a
configured command takes its configured args verbatim, extra configured args append to the
defaults, and `enabled: false` suppresses the launch. Availability on the daemon host is probed
before spawn (issue #300): `ServerDefinition::probe_exec` is a pure `sh -c` invocation (candidates
as argv, never interpolated) that echoes `available:<candidate>` per `command -v` hit and always
exits 0, so the shell runs it over the capability-gated `Exec` channel (#293), parses stdout with
`available_from_probe_output`, and launches via `build_launch_with_availability` /
`launch_for_path_with_availability` — the first probed-available candidate wins and a
probed-but-absent server (no `jdtls` on the host PATH) yields no plan at all instead of an opaque
spawn failure. A settings-configured command skips the probe and always wins. The C API mirrors
the choreography: `kestrel_lsp_probe_request` returns candidates + probe invocation (or JSON null
when nothing can launch), and `kestrel_lsp_launch_plan_with_probe` takes the collected probe stdout
(null = legacy blind default, non-null = constrained). Crash policy lives in `ServerHealthTracker`:
intentional exits stop, crashes restart with exponential backoff (1s–30s) up to 3 restarts per
60s window and then give up, and a run stable for 60s resets the budget.

### Diagnostics store (`kestrel-lsp::diagnostics`)

`DiagnosticsStore` collects `publishDiagnostics` pushes and `textDocument/diagnostic` pull reports
per URI. Incoming UTF-16 ranges are converted to char offsets against the buffer they were reported
for (clamping/snapping per buffer-index rules) and stored as anchors that stick to the flagged
characters (start `Bias::Right`, end `Bias::Left`, so text typed at a boundary is not absorbed) —
so diagnostics survive arbitrary later edits and resolve on query. A publish whose
version is older than the stored version for that URI is discarded as stale; unversioned publishes
always apply. Pull `full` reports replace and remember their `resultId`; `unchanged` reports keep
the diagnostics. Queries cover the whole document, overlap with a char range (zero-width
diagnostics count as points at range edges), the caret point, and strict next/previous by
diagnostic start, plus per-file and project severity counts (an omitted severity counts as an
error, an unrecognised one as information). At most 10,000 diagnostics are kept per document.

## Large files

Files over a threshold (default 8 MB) open in **large-file mode**: chunked lazy load into the rope,
highlighting limited to the viewport ± margin, no soft wrap by default, LSP disabled unless asked.

Loading is implemented by `Buffer::load` / `Buffer::load_with_progress` in `kestrel-buffer`
(`crates/buffer/src/load.rs`): the reader is consumed in 64 KiB chunks and decoded incrementally
(UTF-8 with/without BOM, UTF-16 LE/BE by BOM or heuristic, UTF-32 LE/BE by BOM — checked
before UTF-16 so `FF FE 00 00` is not misread, issue #679; invalid bytes become U+FFFD and are
flagged in `LoadMetadata`, never a panic). The progress callback fires after the first sample
chunk (2 KiB) and after every chunk with the partially-loaded buffer, so the first viewport can
paint before the full load completes; peak memory during load is the rope plus one chunk.
Line endings (LF/CRLF/CR/mixed) are preserved verbatim in the rope and detected into the load
metadata, so saving reproduces the file's original bytes in its original encoding.
Binary data is flagged (`LoadMetadata::is_binary`, git's NUL rule over the whole
stream, UTF-16 exempt; issue #508) and exported as `binary` in
`kestrel_editor_load_info`, so the shell can warn or refuse before a lossy save.
`LargeFileMode` (threshold + feature policy: soft wrap off, viewport-only highlight, LSP off by
default above the threshold) classifies the loaded file; benches and budgets for 10 MB / 100 MB
loads live in `crates/bench`.

## Testing strategy

- Every crate has unit tests; behaviour-level tests over implementation tests.
- Property tests (tear-pbt, pinned dev-only git dependency; `docs/tear.md`) for rope, selections, undo, framing, parser and Vim-bridge invariants. They run in `cargo test --workspace` with bounded runs; `PBT_PROFILE=nightly` deepens them.
- cargo-fuzz targets for the rope, LSP framing and remote framing.
- Criterion benches for anything on the frame path; CI runs a bench smoke (`cargo test --benches`).
- Vim conformance corpus (`tests/vim-corpus`, issue #97): 592 data-driven
  key-sequence → buffer/cursor/mode cases pinning Will's IdeaVim/LazyVim config
  (motions, operators, text objects, registers, dot-repeat, visual, search incl.
  smartcase and the LazyVim `n`/`N` rule, `jj`, surround/commentary/mini-ai/
  argtextobj, `<`/`>` reselect). Live replay covers mode transitions
  (`kestrel-vim::transition`) and basic motions (`kestrel-editor::movement`);
  everything else is `#[ignore]`d per owning issue (#22/#51/#52/#21/#98) and
  lights up as the engine lands. See `tests/vim-corpus/README.md`.

## Diff gutter engine (`kestrel-git::diff`)

The gutter diffs the base blob (HEAD/index) against the live buffer. Lines are tokens
*including* their terminators, so a missing trailing newline is itself a change (git-like).
The engine first runs a linear exact-match scan with a bounded resync search at mismatches
(only verified-equal lines are ever treated as equal, so hunks always reconstruct the new
text exactly); regions it cannot resync within the lookahead go to imara-diff's Histogram
algorithm. This keeps the per-keystroke path free of whole-file hashing/interning: a
100k-line file with 100 scattered edits diffs in well under the 5 ms budget, and
`LineDiffer::rediff` reuses hunks outside the edited line window entirely.

## Staging (`kestrel-git::stage`)

`Repository::stage_file(s)` / `unstage_file(s)` move whole files between the worktree,
index and HEAD, and `stage_hunk(s)` / `unstage_hunk(s)` / `discard_hunk(s)` splice
individual `diff` hunks between the index, HEAD and worktree texts. Index writes go
through `gix::index::File::write` — the `index.lock` lock file atomically renamed over
`.git/index` — so a crash cannot leave a truncated index; callers serialize staging
operations on the background executor (the lock is held only for the write, like git).
Updated entries carry zeroed stat data (safe: readers re-hash on stat mismatch; wrong stat
data alongside changed content could look racily clean). No `.gitattributes` filters or
line-ending conversion are applied — blobs are the exact worktree bytes, which matches an
editor that loads/saves files itself. Hunk splicing is line-range based and validated
(bounds/order/overlap); discarding hunks rewrites the worktree file, never the index, and
requires an explicit confirmation flag because the reverted edits exist nowhere in git.
Every worktree rewrite in this crate (discard, checkout's dirty-file restore, tree
checkout) goes through the shared `repo::write_atomic` helper — sibling temp file, fsync,
rename, directory fsync, permissions preserved — so a crash leaves the old file or the new
file, never a torn one (issue #453). Stage/discard refuse a path whose
parent components (below the worktree root) contain a symlink, so a
symlinked directory cannot smuggle outside bytes into the index or
redirect a discard rewrite outside the worktree (issue #718); a
final-component symlink keeps its per-operation semantics. Tree
replacement refuses symlinked parents before mutating anything too:
the pull fast-forward reset checks every affected path (#774) and
branch checkout checks every old∪new tracked path, plus each
dirty-file snapshot capture (#781), via the shared
`repo::refuse_symlinked_parent_path` helper — so a planted link cannot
redirect a checkout write, removal or snapshot restore outside the
worktree.

## Commits (`kestrel-git::commit`)

`Repository::commit` writes the index tree (nested tree objects built from the index in
git's entry order; unmerged entries are rejected) and advances HEAD via gix's
`commit_as`, with author/committer from config (`user.*`, `author.*`/`committer.*`,
`GIT_AUTHOR_*`/`GIT_COMMITTER_*`) or per-commit `Identity` overrides, and a message from
an explicit string or a comment-stripped template (`clean_commit_message` mirrors git's
default cleanup). `Repository::amend` preserves the replaced commit's parents, author
identity and author timestamp (committer is fresh), taking its tree from the index and
its message from the new options or the old message; it writes the commit object and
moves HEAD with a compare-and-swap ref edit (`MustExistAndMatch` on the old HEAD),
because `commit_as`'s parent check cannot express replacing HEAD — notably for root
commits. Empty results are refused (`NothingToCommit`) unless `allow_empty`. Git hooks
and GPG signing are **not** run/supported on iOS (no subprocesses in the sandbox);
`head_commit`/`commit_info` read commits back through gix for the UI.

### Vim engine contract (`kestrel-vim`, issues #22/#51/#52/#98)

The Vim mode is layered pure functions over `&str` + char offsets, with
one key-sequence replay engine on top. CRLF files round-trip through
the bridge byte-exact (issue #639): the `'\r'` of a pair is terminator,
not content — the cursor clamps to the last content character (`$`,
`A`, `End`, goal columns), word motions treat the pair's `'\r'` as a
blank separator, and breaks the engine inserts or eats (`<CR>`, `o`/`O`,
`J`/`gJ`, linewise delete/change, ex `:d`, insert-mode `<BS>`/arrows)
consume or emit the pair whole. A lone `'\r'` not before `'\n'` stays
ordinary content, so CR-only files keep their single-`'\n'`-line
semantics.

- `motion` (#22): motions incl. counts, goal column, remembered find.
- `register`: unnamed/named/numbered/small/system registers with Vim
  routing (yank → `0`, large delete → `1`–`9` shift, small delete →
  `-`, named yank skips `0`, `"_` black hole). With
  `clipboard=unnamedplus` the unnamed register mirrors the system
  clipboard through the `Clipboard` trait (the shell backs it with
  `UIPasteboard`); reading unnamed prefers the clipboard.
- `operator`: `d c y > < = g~ gu gU` over motions and text objects
  (`iw/aw`, `iW/aW`, quotes, brackets, `ip/ap`), counts multiplying,
  `cw` behaving like `ce`, `dw` never eating the newline and deleting
  to EOL when the word motion clamps at the last word.
- `visual`: `v`/`V`/`<C-V>` selections. Block selections are one range
  per line (`VisualState::selections`), mapping 1:1 onto the editor's
  multi-cursor selections; block operators apply per segment, `$`
  stretches to EOL, `gv` reselects via (line, col) so it survives
  indent edits.
- `search`: `/`/`?` with Vim-regex translation to the `regex` crate
  (magic/very-magic/very-nomagic, `\<`/` \>`, `\zs`/`\ze`, `\c`/`\C`),
  `ignorecase`/`smartcase`/`wrapscan`/`hlsearch`/`incsearch`,
  `n`/`N` following the last search direction (IdeaVim's LazyVim
  remap in #96 layers on top), `*`/`#`, and search history.
- `ex`: `:w`, `:q`, `:wq`/`:x`, `:e`, `:bd[elete][!] [name]`
  (#532: the leading count/range addresses *buffer numbers*, not
  lines, and the name argument is carried verbatim — both surface
  as the typed `BufferDelete` effect for the shell, which owns the
  buffer list and resolves E94/E516/E89; at the C API it encodes as
  `command`/`buffer.close` with additive `buffer`/`range`/`name`/
  `force` fields, plain `:bd` unchanged), `:s///` with flags (`g i I c e n
  p`, `&`/`\1`–`\9`/`\u`/`\U`… replacement), `:<line>`/`::$`/`:.`/`:+n`
  addresses and ranges — numeric, mark (`'a`, `` `a ``, `'<,'>`, `''`,
  #417), and Vim-regex pattern (`/pat/`, `?pat?`, #421) — plus `:noh`.
  File effects are returned for the
  shell (`ExEffect`); `:set`/options belong to #96's config layer
  (bare `:set` lists current values and `:set opt?` queries one
  option, #353). `gf`/`gF` (#531) return `VimEffect::OpenFile
  { path, raw }`: the file name under the cursor (Vim `isfname`
  chars, so `src/Main.java` comes back whole) resolved lexically
  against the current file's directory, else the workspace root
  (`VimState::set_workspace_root`, C API
  `kestrel_vim_set_workspace_root` /
  `kestrel_editor_vim_set_workspace_root`); `raw` is the name as
  written for the shell's workspace-root fallback, `~/…` passes
  through for the shell to expand, and no name under the cursor
  yields an `E447` message. The shell opens `path` (same plumbing
  as `:e`) and reports open failures itself.
- `sneak` (#209): two-character jump (`s{aa}`/`S{aa}`, `;`/`,`
  repeat) gated by `VimState::set_sneak` — the future `set sneak`
  option (#96) calls it; off by default so `s`/`S` keep their
  substitute meanings. Forward jumps are operator-inclusive,
  backward exclusive; a find motion supersedes sneak repeat.
- `easymotion` (#473): label overlay for easymotion-style jumps.
  `easymotion::candidates` computes every forward match of a
  one-char (`f`-style) or two-char (sneak-scan) target after the
  cursor and assigns labels nearest-first from the home-row pool
  (`asdf…`, expanding to two-char labels past the pool, capped at
  the label space). `VimState::begin_easymotion` starts a pending
  label session (capturing any pending operator; exactly one
  match jumps immediately, none is a no-op) and the next fed
  keypresses narrow/resolve/cancel it in Normal, Visual and
  operator-pending alike; a two-char resolution records the
  sneak repeat. With the API opt-in `set_easymotion_overlay`
  (default off; `set easymotion` and the `<Plug>` routing are
  #460), a typed forward `s{aa}` labels instead of
  landing first-match — backward, repeats, counts and surround
  keep sneak semantics. The shell draws the labels from the C API
  (`easymotion_labels` in the vim status JSON, or
  `kestrel_editor_vim_easymotion_labels` /
  `kestrel_vim_easymotion_labels`, begun via
  `…_easymotion_begin(ed/vim, kind, target, out)`) at char offsets;
  bench `vim/easymotion_labels_100k_lines`.
  `set easymotion` (#460) is accepted/stored alongside, and the
  parenthesised `<Plug>(easymotion-s)` / `<Plug>(easymotion-f)`
  mappings tokenise and resolve through the same pending-sneak /
  pending-find machinery (counts, operators and visual included;
  `;`/`,` repeat keys off the shared last-jump memory); other
  `(easymotion-…)` plugs report `Unsupported …` instead of
  silence. Plug jumps label under the same activation rule as
  above (`set easymotion` or the API overlay); with neither they
  keep first-match landing, labels superseding counts when active.
- `state`: Select mode (`gh`/`gH`, `<C-G>` Visual↔Select toggle,
  typing replaces the selection; `map_scope()` = `'s'` for `smap`
  dispatch, #208). `VimState` replays notation strings (`"ciwbye<Esc>"`,
  `"<C-V>jld"`, `":%s/a/b/g<CR>"`) through all of the above with
  dot-repeat, macros (`q`/`@`/`@@`, budget-bounded), snapshot
  undo/redo, and block-insert replication. The editor integration
  will translate its operations onto rope edits and the editor undo
  tree; the mapping layer (#96) consumes `feed`/`feed_key` plus
  `visual_selections()`, `search_input()`, `incsearch_preview()` and
  the pending-operator/count status accessors.
- `config`/`options`/`keymap_vim`/`plugins`/`whichkey` (#96):
  Will's `.ideavimrc` subset, parsed by `VimConfig::load` (never
  fails wholesale; bad lines become per-line `Diagnostic`s). `set`
  options (incl. `number!`-style toggles, `clipboard=unnamedplus`,
  abbreviations) land in `VimOptions` and sync into search/register/
  indent state; `let mapleader`/`maplocalleader`/`g:*`, every
  `*map`/`*noremap` variant, `<expr>` ternaries over `v:count` /
  `v:searchforward`, `if`/`try`/`augroup` shells, `sethandler`
  (recorded, otherwise ignored — Kestrel owns no IDE keymap) and
  the `WhichKeyDesc_*` globals are understood. Mappings are stored
  per-mode-scope in `MappingTable` and consulted by `VimState`
  before raw dispatch (with `timeoutlen` expiry honoured through
  the `feed_at`/`poll_at` fake clock; the C-API status JSON reports
  both the base `timeout` and the mode-derived `timeout_effective`
  — additive, #461). `<Action>(…)` ids map to
  Kestrel command ids via `keymap_vim::action_to_command`
  (`<Plug>` surround/commentary aliases resolve to engine
  behaviours); debugger/Copilot/blame actions are explicit stubs
  that surface `Not available yet: …`. Commands the shell must
  register are exported as specs by `ideavim_command_specs()`.
  The shipped default config is `assets/ideavimrc` (Will's file plus
  the shipped `set highlightedyank` opt-in, kestrel#131; loaded by
  `VimState::load_shipped_ideavimrc`, which enables yank flash without
  any keystroke feed).
  Behavioural plugins are reimplemented from their documented
  gestures only (MIT-clean-room): commentary (`gcc`/`gc{motion}`/
  Visual `gc`), surround (`ys`/`yss`/`cs`/`ds`/`S`, `gsa`/`gsd`/`gsr`
  aliases, bracket padding, tags) and the `iq/aq`/`ib/ab` text
  objects (core since #98) plus `ia/aa`. Since #351 (completed for
  argtextobj in #462),
  `set commentary`/`set surround`/`set mini-ai`/`set argtextobj`
  gate their gestures (off by default; `set no<plugin>` disables
  at runtime; with mini-ai off `iq`/`aq` do not exist and `ib`/`ab`
  are the classic paren-only objects; with argtextobj off
  `ia`/`aa` do not exist).
  Known limits:
  `smap` is parsed but there is no Select mode yet; `set sneak`
  parses but has no engine; wrapped-display `gj`/`gk` uses naive
  char-column segments (the shell supplies the viewport width via
  `set_wrap_width`).
- Plugin behaviours (#98, on the same `VimState` engine):
  `surround` — `ys{motion}{char}`/`ds{char}`/`cs{old}{new}`/visual
  `S{char}` plus `gsa`/`gsd`/`gsr` aliases (opening-bracket targets
  pad with spaces; cursor tracks its character); `commentary` —
  `gcc`/`gc{motion}`/visual `gc` line toggling over the buffer's
  `commentstring` (`VimState::set_commentstring`, default `// %s`);
  mini.ai text objects `iq`/`aq` (any quote) and `ib`/`ab` (any
  bracket — replaces the classic `ib`=parens alias when
  `set mini-ai` is on, #351); argtextobj
  `ia`/`aa` (quote-aware argument splitting, `aa` takes the
  following separator, or the preceding blanks on the last
  argument; gated on `set argtextobj`, #462). All four replay
  live against `tests/vim-corpus`.
- Editor bridge (#205, `kestrel-vim::bridge` + capi `kestrel_vim_*`):
  `VimBridge::feed(editor, notation)` runs the replay engine and
  applies the minimal common-prefix/suffix diff to the editor via
  `Editor::apply_replace_range` — one feed is one undo transaction
  (standalone), except single-char insert-mode insertions which
  group like typed input. When neither side's text changed since
  the last sync (editor buffer version + `VimState::text_version()`
  counters, issue #410) the apply installs selections only, so
  motion-only feeds never copy the document; the C-API
  `feed_at`/`poll_at` paths detect changes by buffer-version delta
  the same way (#326). Selections come from
  `VimState::visual_selections()` (blockwise = per-line
  multi-cursors; the segment containing the Vim cursor carries it as
  its head). External editor changes reconcile in
  `sync_from_editor` (cursor adopts in place; divergent text
  reseeds). Conformance: `tests/vim-corpus/tests/bridge_replay.rs`
  replays the whole corpus bridged vs `VimState` alone (one pinned
  reference-engine panic, #229). Capi exposes
  `kestrel_editor_set_vim_enabled` / `kestrel_editor_vim_feed` /
  `kestrel_editor_vim_mode` / `kestrel_editor_vim_enabled`; engine
  effects (`:w`, messages, shell commands) are retained and drained
  via `kestrel_editor_vim_effects` (#306). Insert-mode `<C-W>` /
  `<C-U>` / `<C-H>` are engine kills recorded for dot-repeat;
  any other unmapped Insert Ctrl key is unconsumed (#352): it
  emits a `VimEffect::UnconsumedKey` (JSON `unconsumed_key` +
  `last_unconsumed_key` in the status JSON), and the editor-path
  feeds return the appended `KestrelStatus::Unconsumed` so the
  shell can fall back to its own handling for that key. Display
  options sync from `VimOptions` onto the editor on every apply
  and after ideavimrc loads (#519): `wrap` → `set_wrap_enabled`,
  `number`/`relativenumber` → gutter presence plus absolute/
  relative gutter numbering (relative shows distances, the cursor
  line absolute or `0`), so `<leader>uw`/`ul`/`uL` and `:set`
  toggles change the next frame; the shell can also drive the
  same switches directly via `kestrel_editor_set_wrap_enabled` /
  `..._set_show_gutter` / `..._set_absolute_line_numbers` /
  `..._set_relative_line_numbers`.
