# Vim folds: editor-owned fold state (issue #741)

Status: **DESIGN ONLY — awaiting Wonder/Will review before any
implementation** (2026-12-17). This document changes no Rust code and is
the subject of a design-only PR; **do not implement the slices in §7
until Wonder/Will have reviewed this PR**. Will's decision (Dec 17,
~11:52 AM ET, issue #741): "Editor-owned folds, full model — queue
it." That ownership decision is settled and is not relitigated here;
everything below it is the proposed contract the future implementation
slices execute against, with the genuinely uncertain points listed in
§11. Type sketches are normative for names and shapes, not compilable
excerpts.

Editor-owned is settled and not relitigated here: the shell only
receives the encoded glyph blob (`KDL1`, `crates/render/src/encode.rs`)
and cannot hide lines itself, so fold state, frame hiding, and
cursor-motion semantics live in `kestrel-editor`, driven by
`kestrel-syntax` fold ranges, surfaced additively through
`kestrel-capi`. Where Vim/Neovim and this document disagree, this
document wins and names the deviation; otherwise Vim 9.1 semantics
(the reference `crates/vim/src/motion.rs` already probes against)
are the default.

## Ground truth on `main` when this was written

Verified by reading the code on `origin/main` at `04d9285`
(2026-12-17), not from the issue text. The earlier WIP verification was
at `2e1b8a0`; the only commit between them is a `shape_ascii` width fix
in `crates/text/src/layout.rs` (#846), unrelated to the paths below.
Code line references use the files as they exist at `04d9285`.

- **Effect layer done (#827, `dc167a8`).** `FoldAction` (13 variants)
  and `VimEffect::Fold { action, line }` in `crates/vim/src/state.rs`;
  `do_z_fold` consumes a typed count and drops it (`self.count = None`)
  with a comment deferring count-carrying. Encoded as
  `{"kind":"fold","action":…,"line":…}` by `effects_value` in
  `crates/capi/src/vim.rs`, shared by the pure-Vim and editor paths.
  Tests: `crates/vim/tests/fold_effects.rs`, plus capi
  `fold` tests. Nothing consumes the effect: no fold state exists
  anywhere below it.
- **Fold ranges exist, consumed nowhere in the editor.**
  `Folder::fold_ranges` / `FoldRange { start_byte, end_byte,
  start_row, end_row }` in `crates/syntax/src/fold.rs`, sorted by
  start byte then outermost end byte, deduped, multi-line only;
  `hidden_line_range()` returns the half-open range
  `(start_row + 1)..(end_row + 1)` — the hidden line numbers
  `start_row + 1 ..= end_row`. Crossing ranges are possible from
  queries and are normalized at install. `fold_ranges_best_effort`
  falls back to lexical bracket folds for Blood (no grammar). No caller
  in `crates/editor`, `crates/capi`, or `crates/render`.
- **The frame has two row spaces today.** `Viewport::first_row`
  (`crates/editor/src/frame.rs`) is a logical line when wrap is off
  and a `WrapMap` display row when wrap is on. `visible_rows`
  resolves display rows to `(logical_line, segment)` through
  `WrapMap` (`crates/text/src/wrap.rs`, indexed over *all* logical
  lines, incrementally spliced per edit) or streams logical lines
  directly unwrapped (#327). The return value is a bare
  `EncodedFrame { damage, primitives }`: the shell gets **no**
  visible-row or total-row feedback of any kind.
- **Damage is already trivial.** v1 damage is always the full
  viewport rect, so fold toggles need no damage-contract change.
- **Highlights are the install precedent.** `Editor::set_highlights`
  / `set_syntax_highlights` / `clear_highlights` install stateless spans
  (`crates/editor/src/frame.rs`); capi's
  `refresh_syntax_highlights` (called from `frame_impl`) keeps an
  `IncrementalSession` current: synchronous first parse,
  background incremental reparses, `highlights_dirty` +
  `syntax_version` / `syntax_covered_lines` bookkeeping in
  `crates/capi/src/editor.rs`, committed tree reachable via
  `IncrementalSession::committed_tree()` / `committed_source()`
  (`crates/syntax/src/incremental.rs`). `Editor::reseed`
  (`crates/editor/src/view.rs`) drops highlights and the wrap map and
  bumps `buffer_epoch` (#565). Folds mirror all of this — with one
  difference: highlights are stateless spans, folds carry user
  state (which ones are closed), which is §3.
- **Motions live in three places.** `crates/editor/src/movement.rs`
  (pure `(text, pos)`, char offsets), `crates/vim/src/motion.rs`
  (pure over `&str` + `MotionContext { goal_column, viewport_top,
  page_lines, last_find, marks }`), and `crates/vim/src/bridge.rs`
  (`VimBridge::sync_from_editor` / `apply_to_editor` fast path keyed
  on buffer version + epoch + Vim `text_version`, #326/#410/#565).
  `frame_impl` syncs the shell viewport into Vim `H`/`M`/`L` via
  `set_viewport_top(viewport.first_row)` + `set_page_lines(row_count)`
  (#528), documented as exact unwrapped and approximate wrapped.
  `kestrel-vim` already depends on `kestrel-editor` (the bridge), so
  shared fold types belong in `kestrel-editor`.
- **No fold options exist.** `VimOptions` (`crates/vim/src/options.rs`)
  has no `foldlevel` / `foldenable`; unknown `:set` names error
  `E518`. `sync_display_options` in the bridge is the precedent for
  pushing Vim options into `Editor` config on every feed.
- **Core has no hit-test.** Clicks enter as `SetSelections` /
  `kestrel_editor_set_selection_utf16` / `..._set_selection_line_col`
  in logical coordinates; the shell does its own
  `y → first_row + row` math. Core can only fix click mapping by
  exporting the row mapping (§1, shell slice S in §7).
- **PR discipline.** CONTRIBUTING: issue first, ~500 changed lines
  per PR, tests required, criterion benches + budgets for
  frame-path code (`crates/bench/budgets.toml`, `editor/frame_*`),
  fuzz targets for parsers of external bytes, `ARCHITECTURE.md`
  updated when a contract changes. The slice plan in §7 is sized
  against that guideline.

## Decisions taken

**Settled by Will (issue #741, Dec 17; do not relitigate):**
Editor-owned folds, full model. Core owns fold state, frame hiding,
placeholder emission in the blob, and fold-aware cursor motion; the
shell consumes the encoded frame blob and additive metadata only. The
shell cannot hide lines itself and must not become the fold owner.

**Design decisions taken in this document** (proposed for Wonder/Will
review; each is applied consistently across the sections and slices,
and the uncertain ones are called out in §11):

1. **One authoritative fold model in `kestrel-editor`.** `Editor` owns
   `FoldState`; `VimState` holds a snapshot clone updated through the
   bridge so a single `feed` sees its own fold changes. Both sides run
   the same pure `FoldState::apply_action` transition.
2. **One composed row space.** `Viewport::first_row` is always a
   display row in the folded-then-wrapped space (visible logical lines,
   expanded by `WrapMap` when wrap is on), replacing today's
   mode-dependent meaning. With no closed folds this is bit-identical
   to today's rows.
3. **Hidden lines disappear from frame rows.** `visible_rows` emits
   header rows only; a closed fold's header gets a `fold_background`
   rect and an ASCII suffix `  ... N line(s)` inside ordinary `KDL1`
   primitives. No wire-format change, no new primitive tag.
4. **Additive metadata and exports only.** `FrameInfo` (last frame's
   row mapping/fold headers, viewport-sized), `display_row_count`,
   logical↔display row queries, `fold_action`, and `set_fold_ranges`
   are new Rust/C exports; existing signatures and JSON keys do not
   change. `kestrel.h` is regenerated with cbindgen.
5. **Fold sources in v1:** syntax fold queries from `kestrel-syntax`
   (`Folder::fold_ranges`), lexical bracket folds for Blood, manual
   open/close state from `z…` commands and `foldlevel`, and an
   optional programmatic range installer (`set_fold_ranges`). No
   marker or indent fold methods in v1 (§2.3, §9).
6. **Identity is exact byte anchors remapped per edit.** Closed-state
   overrides live in `manual: BTreeMap<FoldKey, bool>`; unmatched keys
   are dropped at reconcile. Edits into hidden text open the covering
   fold first; no selection endpoint can rest on a hidden line.
7. **Foldlevel/options:** `foldenable` defaults true, `foldlevel`
   defaults 99 (all open on open); `:set foldlevel` / `:set
   foldenable` are parsed. No `foldlevelstart` in v1.
8. **Motion classes A/B/C** (§4.1): visible-line stepping, open-on-land
   (search/marks/percent/undo), and logical-compute-then-snap; word
   motions skip past hidden folds rather than sticking on headers.
9. **In-memory persistence only.** Fold state lives with the `Editor`
   and is not written to disk or restored after close/reopen; reseed
   clears it. `foldenable`/`foldlevel` come from the ideavimrc on each
   session (§9).

## Goals and non-goals

**Goals**

- Make the shipped `z…` fold commands actually hide/unhide lines when
  driven through `kestrel-vim`/the Vim bridge and through the C ABI.
- Give the shell a self-contained frame it can draw without knowing
  about folds, plus additive metadata for scrollbar extent, click
  mapping, and scroll anchoring.
- Preserve the current frame and motion behavior bit-for-bit when no
  fold is closed, so the existing shell pin keeps working.
- Keep the frame and keystroke paths O(viewport + log F), never
  O(document), with explicit benches/budgets for fold-closed frames.
- Keep fold semantics in one pure transition function and one shared
  motion model across editor, Vim, and capi.

**Non-goals (v1)**

- Shell-owned fold state, hiding, or motion logic (settled against).
- `foldmethod=marker`, `foldmethod=indent`, `foldmethod=expr`, or
  `foldmethod=diff`; `foldtext`/`foldcolumn` customization; fold
  operations in the undo history; persisted fold state across
  close/reopen; horizontal scroll `foldopen=hor`; folding in the
  render crate; editor-side hit-testing.

## The model in one paragraph

One state type, `FoldState` in a new `crates/editor/src/fold.rs`,
holds the installed ranges, the `foldlevel`, and per-fold manual
overrides keyed by byte anchors. `Editor` owns the authoritative
`FoldState`; `VimState` holds a snapshot clone installed by the
bridge so a single `feed("zcj")` sees its own fold change
mid-sequence, and the bridge writes the snapshot's closed-state
back afterwards. Both sides run the *same* pure transition function
(`FoldState::apply_action`), so there is exactly one place where
`zc` semantics live. Everything that needs to know "which lines are
hidden" — frame rows, editor movement, Vim motions — reads one
derived value: the sorted, disjoint hidden-line ranges from
`FoldState::hidden_lines()`. A **display row** is then defined once:
rows of visible logical lines, expanded by `WrapMap` segments when
wrap is on. When no fold is closed, display rows are exactly
today's rows in both wrap modes, which is what makes the whole
change additive for the current shell pin.

### Type sketch (normative names)

```rust
// crates/editor/src/fold.rs
/// Highest stored foldlevel: every realistic fold (level <= 99) is open.
/// Stored foldlevel is clamped to `0..=FOLD_LEVEL_ALL_OPEN`.
pub const FOLD_LEVEL_ALL_OPEN: i32 = 99;

pub struct FoldState {
    ranges: Vec<InstalledFold>,          // laminar, outermost-first
    manual: BTreeMap<FoldKey, bool>,     // key -> closed override
    foldlevel: i32,                      // 0..=FOLD_LEVEL_ALL_OPEN; default 99
    enabled: bool,                       // `foldenable`; default true
    version: u64,                        // bumps on any visible change
}

pub struct InstalledFold {
    pub key: FoldKey,                    // byte anchor, current coords
    pub start_row: usize,
    pub end_row: usize,                  // inclusive, FoldRange shape
    pub level: u32,                      // 1 = outermost
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FoldKey { pub start_byte: usize, pub end_byte: usize }

impl FoldState {
    pub fn install(&mut self, ranges: &[kestrel_syntax::FoldRange]);
    pub fn apply_action(&mut self, action: FoldAction,
                        line: usize, count: Option<NonZeroUsize>);
    pub fn hidden_lines(&self) -> &[Range<usize>];   // cached, rebuilt on version bump
    pub fn is_closed_header(&self, line: usize) -> Option<&InstalledFold>;
    pub fn enclosing(&self, line: usize) -> impl Iterator<Item = &InstalledFold>;
    pub fn remap_edit(&mut self, replaced: Range<usize>, new_len: usize); // char coords
    pub fn reveal_line(&mut self, line: usize);     // `zv` at a line
    pub fn adopt_fold_closed_state(&mut self, manual: BTreeMap<FoldKey, bool>,
                                   foldlevel: i32, enabled: bool); // bridge write-back
    // ... accessors: foldlevel, set_foldlevel, enabled, set_enabled,
    // version, max_level, ranges, clear
}
```

`FoldAction` stays in `kestrel-vim` for the effect JSON, but the
transition table needs it in the editor. Decision: move the enum
definition to `crates/editor/src/fold.rs` and re-export it from
`kestrel_vim::state` (`pub use kestrel_editor::FoldAction;`) so
every existing path — `kestrel_vim::state::FoldAction`, the
`as_str()` spellings, the fold-effect tests — keeps compiling
unchanged. `apply_action` is pure over `FoldState` (+ line/count);
it does no text access, because everything it needs (containment,
recursion, levels) is in the installed ranges.

## §1 Frame contract

### 1.1 `Viewport::first_row` becomes the display row, uniformly

**Decision:** redefine `first_row` as an index into the composed
display-row space (fold filter, then wrap expansion) in *both*
wrap modes, replacing today's mode-dependent meaning. The rustdoc
on `Viewport` is rewritten accordingly; the field name and type do
not change.

Compatibility: with no closed folds the composed space is
bit-identical to today's space (unwrapped: display row = logical
line; wrapped: `WrapMap` row). The current shell pin therefore
behaves identically until the user actually closes a fold, and
after closing one it still renders correctly (the blob is
self-contained) — only its scrollbar extent and click math drift,
which the shell slice S (§7) fixes by consuming §1.4. This is the
only reading under which "editor hides lines" and "shell feeds
back a scroll offset" can both hold: an offset in logical lines
cannot name a viewport whose first visible line the editor chooses.

`row_count` stays "display rows to produce"; frame height, damage,
and primitive layout are unchanged in shape (§1.5).

### 1.2 How lines are hidden

`visible_rows` iterates display rows instead of logical lines /
raw `WrapMap` rows. The editor gains a display-map layer (owned by
`Editor`, in `frame.rs` or `fold.rs` — slice 3 picks; this doc
calls it the display map):

- Unwrapped: display row ↔ logical line by binary search over
  `hidden_lines()` — `logical = row + hidden_before(row)` inverted;
  no per-line allocation (§6).
- Wrapped: display rows expand each *visible* logical line into
  its existing `WrapMap` segments. `WrapMap` itself is untouched
  and still covers hidden lines (its splice logic and its many
  tests stay valid); the display map is a prefix-sum cache over
  visible lines (§6).
- The `first >= end` clamping behaviour is preserved against
  `display_row_count()` instead of `line_count()` /
  `map.row_count()`.

A closed fold contributes exactly its header line's rows. Hidden
lines are never shaped, swept for highlights, or given selection
rects/carets — they do not exist as far as `frame_inner`'s loops
are concerned, which keeps the O(viewport) shaping bound (#409,
#509) intact. `VisibleRow` gains one field:
`fold: Option<FoldRowInfo>` where `FoldRowInfo { hidden_lines:
usize, level: u32 }` is set on a closed fold's header row (first
wrap segment only carries the background, last segment carries the
suffix — §1.3).

### 1.3 Placeholder rendering

The placeholder is ordinary `EncodedFrame` primitives — **no wire
change**: `KDL1` stays version 1, no new primitive tags, the old
shell renders folds it has never heard of. For a closed fold's
header row (paint order respected — after current-line highlight,
under glyphs, in the selection-rect layer):

1. A full-text-width background `Rect` in a new
   `FrameTheme::fold_background` (default: same value as
   `current_line`). On a wrapped header, the rect covers every
   segment row of the header line.
2. The header line's glyphs, shaped and highlighted exactly as
   today (syntax colours on the header stay meaningful).
3. A suffix glyph run appended after the header text on its **last**
   display row, shaped through the same `LayoutCache`, in a new
   `FrameTheme::fold_placeholder` (default: same value as
   `gutter_foreground`). Text is exactly
   `format!("  ... {hidden} line{s}")` with `s = ""` when
   `hidden == 1` — ASCII only, because glyph ids are resolved
   against the shell's font and `⋯` coverage is not guaranteed.
   The suffix is clipped by the same #409 clip edge as any glyph;
   a header wider than the viewport simply shows no suffix
   (documented; the background rect still marks the fold).
4. The gutter keeps the header's line number. No chevron glyph in
   v1: gutter width must not change when folds install (text would
   jump sideways on first parse), and click targets are shell work
   (slice S in §7). Relative line numbers (`relativenumber`) count
   **visible-line distance** to the cursor line, matching Vim's
   screen-line behaviour — computed from display rows, not
   `logical_line` differences. (`gutter_number_text` currently
   takes a logical line; slice 3 re-keys it.)

Adding two fields to `FrameTheme` is additive for callers using
`..FrameTheme::default()` but is a source-breaking change for any
external exhaustive struct literal. In this workspace grep finds only
the definition and its `Default` impl constructing `FrameTheme` (no
extra literal sites to fix); the Swift shell consumes frame primitives,
not `FrameTheme` (`FrameTheme` is not exported through capi today).

Selections: the per-row rect loop already intersects char ranges
per visible row. One addition — if a selection covers any char of
a closed fold's hidden span, the header row's rect extends to the
clip edge, so `Vj` over a fold *looks* like the fold is selected
(Vim behaviour). Carets never target hidden lines (§3.4 invariant),
so `caret_primitives` needs no change beyond consuming the new
rows; a head that somehow lands hidden finds no row and emits no
caret (today's `None` behaviour — safe, and unreachable by
invariant).

### 1.4 Hidden-line metadata: additive, outside the blob

No existing C signature changes; no existing JSON loses or
reorders a field. New surfaces:

**Rust (`kestrel-editor`):**

```rust
pub struct FrameInfo {
    pub first_row: usize,            // echoed viewport, post-clamp
    pub row_count: usize,            // display rows produced
    pub total_display_rows: usize,   // whole buffer, composed space
    pub total_logical_lines: usize,
    pub first_logical_line: Option<usize>,  // of first produced row
    pub last_logical_line: Option<usize>,
    pub anchored_first_row: usize,   // §1.6
    pub rows: Vec<FrameRowInfo>,     // one per produced display row
}
pub struct FrameRowInfo {
    pub display_row: usize,
    pub logical_line: usize,
    pub fold: Option<FrameFoldInfo>, // closed header: { hidden_lines, level, end_line }
}
impl Editor {
    pub fn last_frame_info(&self) -> Option<&FrameInfo>;
    pub fn display_row_count(&mut self) -> usize;  // ensures maps like frame does
    pub fn logical_line_for_display_row(&self, row: usize) -> Option<usize>;
    pub fn display_row_for_logical_line(&self, line: usize) -> Option<usize>;
    pub fn fold_state(&self) -> &FoldState;
    pub fn apply_fold_action(&mut self, action: FoldAction, line: usize,
                             count: Option<NonZeroUsize>);
    pub fn set_fold_ranges(&mut self, ranges: &[FoldRange]);
    pub fn clear_fold_ranges(&mut self);
    pub fn set_fold_enabled(&mut self, enabled: bool);
    pub fn set_foldlevel(&mut self, level: i32);
    pub fn reveal_line(&mut self, line: usize);
    pub fn adopt_fold_closed_state(&mut self, manual: BTreeMap<FoldKey, bool>,
                                   foldlevel: i32, enabled: bool);
}
```

`display_row_for_logical_line` on a hidden line returns its
innermost enclosing closed fold's header row — the row a user
clicking "where that line would be" means. `frame_inner` stores
the `FrameInfo` it just produced (replacing the previous one);
`rows` is bounded by `row_count`, so the allocation is
viewport-sized like everything else in the frame path.

**C ABI (`kestrel-capi`, all new exports):**

```c
KestrelStatus kestrel_editor_frame_info(ed, KestrelString *out);        // JSON, below
KestrelStatus kestrel_editor_display_row_count(ed, size_t *out);
KestrelStatus kestrel_editor_logical_line_for_display_row(ed, size_t row, size_t *out);
KestrelStatus kestrel_editor_display_row_for_logical_line(ed, size_t line, size_t *out);
KestrelStatus kestrel_editor_fold_action(ed, const char *action, size_t line, int64_t count);
KestrelStatus kestrel_editor_set_fold_ranges(ed, const size_t *start_rows,
                                             const size_t *end_rows, size_t count);
```

`kestrel_editor_frame_info` returns the last frame's `FrameInfo`
as one JSON object via the usual core-owned `KestrelString`
(pre-frame: `first_logical_line: null` and an empty `rows`, still
`Ok`). Shape (additive for any future reader; today's shell never
calls it):

```json
{"first_row":0,"row_count":60,"total_display_rows":812,"total_logical_lines":1043,
 "first_logical_line":0,"last_logical_line":88,"anchored_first_row":0,
 "rows":[{"display_row":12,"logical_line":12,"fold":null},
         {"display_row":13,"logical_line":13,
          "fold":{"hidden_lines":17,"level":1,"end_line":30}}]}
```

`fold_action`'s `action` takes the `FoldAction::as_str()` spelling
(`"close"`, `"toggle_recursive"`, … — the same strings the effect
JSON carries, so the shell has one vocabulary); unknown spellings
return `InvalidArgument`. `count < 0` means "no count"; `count`
values are clamped into `NonZeroUsize` (`0` → 1). This export is
the non-Vim command path (menus, gutter clicks, keymap commands)
and what slice 8's tests drive. `set_fold_ranges` installs manual
fold ranges from row pairs (it constructs `FoldRange`s with byte
fields derived from the buffer's line starts, then `Editor::set_fold_ranges`
normalizes/clamps them); `count == 0` clears manual ranges and returns
the editor to syntax-driven folds on the next refresh. While manual
ranges are installed, capi's `EditorState` sets `folds_manual = true`
so `refresh_syntax_folds` does not overwrite them until the next
`kestrel_editor_set_language` (which resets the flag and installs
syntax folds). Unlike `kestrel_editor_set_highlights`, this export does
**not** clear `syntax_language` or the syntax session, so highlighting
and indent keep working. Regenerate `crates/capi/include/kestrel.h`
with cbindgen in the same slice (`header_hygiene` tests compile it).

### 1.5 Damage and invalidation on toggle

None needed, and the slices must not invent any: damage is always
the full viewport rect, `frame` is a pure function of editor state
+ viewport, and the shell re-frames after every feed. A fold
toggle is just a state change the next frame sees. Two caches do
need explicit invalidation, both keyed on `FoldState::version`:
the `hidden_lines()` cache and the wrapped display-map prefix
sums (§6). `LayoutCache` entries are content-keyed and unaffected.

### 1.6 Keeping shell scroll and Vim `H`/`M`/`L` sane

The shell owns the scroll offset; core must not yank it silently,
but a fold closing *above* the viewport shifts every display row
down-numbered, so re-feeding the old `first_row` would jump the
view. Rule:

- `Editor` remembers the logical line that headed the last frame.
  Whenever `FoldState::version` changes (toggle, install, level
  change, reseed), the next frame's `anchored_first_row` is the
  display row of that same logical line — or of its enclosing
  fold's header if the line is now hidden, or the clamped last
  row. When nothing changed it equals the clamped `first_row`.
- `frame_impl` keeps using the shell's `first_row` for the blob
  (the shell stays authoritative, per the existing #528 comment),
  but the Vim sync stops feeding raw `first_row` to
  `set_viewport_top`: it converts the current viewport's first display
  row to a logical line through the display map (computing it after
  `encode_frame` from the fresh `FrameInfo`, or before encode via the
  same map; the Vim sync only affects subsequent feeds, so either
  ordering is safe, but it must not read a stale pre-encode map).
  It calls `set_viewport_top(first_logical_line)` and
  `set_page_lines` receives the count of *visible logical lines in
  this frame* (`last - first` over visible lines, i.e. produced header
  lines), falling back to `row_count` pre-first-frame. `MotionContext`
  keeps its logical-line units; §4 makes `H`/`M`/`L` walk visible
  lines from there. The explicit
  `kestrel_editor_vim_set_viewport_top(ed, line)` export keeps its
  current logical-line meaning — documented in its rustdoc so the
  shell does not pass display rows to it by mistake.
- A shell that reads `anchored_first_row` and adopts it after a
  fold change gets a stable view; a shell that doesn't (the
  current pin) gets a clamped, still-sane frame. `viewport_top`
  in the Vim status JSON stays a logical line.

## §2 Install/refresh lifecycle

Mirror `refresh_syntax_highlights` exactly; do not build a second
parse pipeline.

### 2.1 Editor side

`Editor::set_fold_ranges(&mut self, ranges: &[FoldRange])`
(counterpart: `clear_fold_ranges`, `fold_ranges()` accessor).
Install is where untrusted shape is normalized — queries are
ours, but the C ABI accepts row pairs from the shell, and a stale
install against a since-edited buffer is a normal occurrence
(§2.2), so install never trusts its input:

1. Drop ranges with `end_row <= start_row`; clamp rows/bytes to
   the buffer; drop a range whose clamped form is single-line.
2. Sort by `(start_byte asc, end_byte desc)` (the `fold.rs`
   order) and dedup exact duplicates.
3. **Laminarize:** fold sets must nest or be disjoint. Walk with a
   stack; a range that *crosses* the stack top (starts inside it,
   ends outside it) is dropped. (Tree-sitter queries can produce
   crossings — e.g. a parameter-list fold and a body fold sharing
   lines; today's shipped queries mostly nest, but the editor must
   not depend on that.) Dropping the later, inner-start range
   keeps the outer fold the user sees in the gutter.
4. Compute `level` = stack depth at insertion (outermost = 1), capped
   at `FOLD_LEVEL_ALL_OPEN` (99) so the default `foldlevel = 99`
   opens every fold.
5. Reconcile closed state against the previous install (§3.3).

Install cost is O(F log F) for the sort, F = folds in file —
paid per reparse commit, like the highlight install's sort.

### 2.2 Capi side: `refresh_syntax_folds`

New `EditorState` fields beside the syntax ones:
`manual_folds: bool`, `syntax_folder: Option<Folder>`, `folds_dirty:
bool`, `folds_version: Option<u64>` (buffer version the installed
syntax ranges describe). `frame_impl` calls `refresh_syntax_folds(state)`
immediately after `refresh_syntax_highlights` (order matters:
highlights own the `poll_syntax_job` commit; folds read the result).

- **Manual ranges take precedence.** While `manual_folds` is true (set
  by `kestrel_editor_set_fold_ranges` with `count > 0`), the refresh
  is a no-op: manual ranges survive edits (anchors remap per §3.2)
  until `kestrel_editor_set_language`, `kestrel_editor_set_fold_ranges`
  with `count == 0`, or reseed. Manual highlights
  (`kestrel_editor_set_highlights`) drop the syntax session and clear
  *syntax-driven* folds, but do not clear manual ranges.
- **No language installed** (`syntax_language == None`): syntax folds
  are absent; manual folds (if any) stay installed.
- **First refresh after install/reseed:** the highlight path has
  just done its synchronous initial parse (#407), so
  `committed_tree()` exists: compile the `Folder` once
  (`LanguageRegistry::folder`), compute over the **whole
  document** — folds are global state, not viewport state, so
  unlike highlights there is no ±margin window and no
  `covered_lines` bookkeeping — and `set_fold_ranges`.
- **Steady state:** recompute only when the committed tree's
  version advances past `folds_version` (i.e. the frame where
  `poll_syntax_job` reports `Committed`, or the net-zero-edit
  path sets `syntax_version`). While a reparse is in flight,
  the previously installed ranges stay — they are in *current*
  buffer coordinates because the editor remaps them on every edit
  (§3.2), so serving them stale-but-shifted is the exact analogue
  of serving the shifted highlight cache (#411). On
  `SyntaxPoll::Failed` the session is dropped by the highlight
  path; folds keep their last ranges and `folds_dirty` stays set,
  so the next frame's fresh initial parse reinstalls them.
- **Dirty tracking:** `folds_dirty = true` on language set, on
  reseed (`replace_bytes_impl` where it already sets
  `highlights_dirty`), and whenever `syntax_version` advances
  beyond `folds_version`. Scrolling never dirties folds.
- **Blood / grammar-without-tree:** `registry.folder(Blood)` fails
  (`SyntaxError::UnknownLanguage`, since Blood is not in the builtin
  grammar registry) and there is no committed tree. Fall back to
  `fold_ranges_best_effort(language, None, src)` (lexical bracket
  folds, `lexical_folds`) recomputed when the buffer version changes.
  Note `lexical_folds`' row counting is O(pairs × prefix); slice 7
  fixes that in `fold.rs` (count rows in one pass — small, in-lane for
  syntax). Fixing it is preferred over a size cap; it is a cold path
  either way, but `set_language`/reseed must not make open O(n²).
- **Clearing:** `clear_syntax_language` (language `none`/path with no
  grammar) clears syntax-driven folds and resets `folds_version` /
  `syntax_folder` (manual ranges, if installed, are left alone);
  manual highlights clear syntax-driven folds only; reseed calls
  `Editor::clear_fold_ranges()` and resets all of `folds_version`,
  `syntax_folder`, `manual_folds`, `folds_dirty`. A plain-text buffer
  therefore has no folds and every `z…` command is a well-defined
  no-op at the editor (the effect still flows for shell
  logging/telemetry).

### 2.3 Fold sources in v1

| Source | v1 | Where |
|---|---|---|
| Syntax tree queries | yes | `LanguageRegistry::folder(lang)`, `Folder::fold_ranges` over committed tree, whole document, per language in `crates/syntax/queries/*/folds.scm` |
| Lexical bracket fallback (Blood) | yes | `fold_ranges_best_effort` / `lexical_folds`, `crates/syntax/src/fold.rs` |
| Manual open/closed state | yes | `FoldState.manual` written by `z…` actions and `foldlevel`; does not create new ranges |
| Programmatic range install | yes (optional surface) | `Editor::set_fold_ranges` / `kestrel_editor_set_fold_ranges`; shell or tests supply row pairs |
| `foldmethod=marker` (`{{{`/`}}}`) | no | would need a marker scanner and distinct `foldmethod` semantics; out of scope (§9) |
| `foldmethod=indent` | no | see below |
| `foldmethod=expr` / `diff` | no | out of scope (§9) |

**Decision:** no language ⇒ no syntax folds. There is no
`foldmethod=indent` emulation in v1. Justification: (a) Vim's
indent method is a distinct `foldmethod`, not a fallback of the
syntax method — inventing it silently would diverge from the Vim
semantics this feature exists to match; (b) indent-derived ranges
would be replaced by tree-sitter ranges the moment a grammar
installs, thrashing closed-fold identity (§3.3 drops every
unmatched anchor, so folds would pop open on language detection);
(c) the one no-grammar case we actually ship, Blood, already has
the lexical bracket path in `fold.rs`. `foldmethod` as a user
option is out of scope (§9). Marker folds are likewise absent in v1
rather than approximated.

## §3 Closed-fold identity

Highlights can be stateless because re-deriving a span wrong for
one frame is invisible. Closed folds cannot: if identity is lost
on every reparse, typing pops folds open. The rule has three
parts: anchors, remapping, reconciliation.

### 3.1 Identity is a byte anchor pair

A fold's identity across time is its `FoldKey { start_byte,
end_byte }` **in current buffer byte coordinates**. Manual
open/closed overrides (`manual: BTreeMap<FoldKey, bool>`) and
only they carry user intent; the installed range list is a
derived view rebuilt per install. Effective state of an installed
fold: `manual.get(key)` if present, else `level > foldlevel`
(§5). Rows are not identity: they are recomputed at install and
shifted by remapping between installs. Start/end *bytes* are the
most stable handle available — they survive edits elsewhere in
the file exactly, which is the common case, and tree-sitter
reproduces them exactly for an unchanged node after an
incremental reparse.

### 3.2 Every buffer mutation remaps anchors

The editor remaps all fold data (installed ranges' keys/rows and
every `manual` key) through each applied edit transaction, so
between reparses the installed set is always in current
coordinates. Remapping one replacement of char range `a..b` by
`n` chars — performed in char offsets against `Buffer` (the
editor's native unit; byte keys are converted through
`byte_to_char`/`char_to_byte` once per transaction for the keys
that move), delta `d = n - (b - a)`. Each endpoint is treated
independently, which covers straddling folds (start before `a`, end
after `b`): the start stays, the end shifts by `d`.

- Key (or endpoint) entirely before `a`: unchanged. Entirely
  at/after `b`: both ends shift by `d`.
- A boundary inside `a..b`: a fold **start** sticks to `a`
  (the replacement's start), a fold **end** sticks to `a + n`
  (its end). Consequences, all intended: editing strictly inside
  a fold grows/shrinks it to cover the new text; deleting a
  fold's whole span collapses it to an empty key (dropped at the
  next reconcile, §3.3); typing at the exact header start does
  not swallow the fold (start boundary in the replaced range
  sticks to `a`, remaining the fold start).
- Rows shift by the transaction's line delta for ranges after the
  edit; ranges intersecting the edit get rows recomputed from
  their remapped keys via `Buffer::line_of_char` at remap time
  (only intersecting folds pay this — bounded by nesting depth
  plus neighbours). A multi-cursor `Transaction` applies its edits
  last-to-first (`edit.rs::apply_edits`); `after_transaction`
  remaps fold keys in that same reverse order (or applies all
  edits as one simultaneous map) so multi-cursor offsets stay
  consistent.

Hook points (all inside `Editor`, one private
`fn after_transaction(&mut self, tx: &edit::Transaction)` so no
path can forget): the text arms of `Editor::handle` (the applied
`Transaction` is already in hand), and the undo/redo step applier
in `view.rs` (each `step.edits` transaction applied to the buffer
in order; forward and inverse transactions both go through the
same helper). The Vim bridge
mutates the editor only through `Editor::handle`, so it is
covered without bridge code. `reseed` does not remap — it clears
(§2.2), like it clears highlights and undo. Remapping is skipped
entirely when no ranges are installed, so the no-folds keystroke
path is byte-for-byte today's. When installed, the cost is a
binary search to the first affected key plus a suffix shift —
O(F) worst-case pointer moves per transaction, no allocation;
§8 benches the 100k-line file with folds installed.

### 3.3 Reconciliation at install

`set_fold_ranges` builds the new laminar set (§2.1), then:

- A new range whose key exactly equals an old installed key
  keeps whatever the old fold's effective state resolves to —
  which falls out naturally: `manual` is keyed by that same key,
  and the level is recomputed but a same-key fold in about the
  same tree position recomputes to the same level.
- `manual` entries whose key matches no new range are **dropped**.
  This is the "fold edited away" rule: change `fn f() {` … `}` so
  the node moves/resizes, the anchor matches nothing after
  reparse, and the override dies — the new range at about that
  place takes the level-derived default (open, at the default
  foldlevel). Matching by fuzzy overlap instead was rejected:
  overlap matching resurrects overrides onto *different* nodes
  after refactors (paste a second similar function and it
  inherits the first's closed state), which reads as haunted.
  Exact match has a failure mode too — edit inside a closed fold,
  its end key moves, override drops, fold opens at next commit —
  and §3.2 exists precisely to make that rare: because anchors
  remap through the edit, the post-edit key usually *is* what
  the reparse produces. The residual case (edit changes the
  node's extent structurally, e.g. adding a line that extends
  the block) opens the fold once. That is Vim-consistent:
  `foldmethod=syntax` folds are re-derived from syntax, and Vim
  likewise does not preserve manual state for a fold whose
  defining syntax changed shape.
- Undo/redo are *just edits* for identity: undoing text remaps
  anchors back through the inverse transactions, so a closed
  fold shifted by an edit returns with it. Fold toggles
  themselves are never undo steps and are not restored by undo
  (also Vim: `z` commands leave no undo history). Undo that
  resurrects deleted text does not resurrect its dropped
  override; the level rule decides. Documented deviation cost:
  none vs Vim.

### 3.4 The cursor invariant

**Invariant: no selection head or anchor ever rests on a hidden
line.** Every state change that could hide the cursor's line
prevents it at the moment of change:

- `Editor::apply_fold_action` / `set_fold_ranges` /
  `set_foldlevel` / re-enable: after applying, any selection
  endpoint on a now-hidden line moves to the enclosing closed
  fold's header line (char = that line's start; the Vim bridge's
  normal-mode clamp and the editor's `clamped()` put it onto a
  char). Selections re-merge through `SelectionSet::add`. This
  matches Vim: `zc` with the cursor inside the fold puts the
  cursor on the fold's first line.
- Conversely, **an edit that would change hidden text opens the
  fold first**: if any selection's replaced range in a
  `handle` text command intersects a hidden line, the editor
  records manual *open* overrides for every closed fold covering
  the range before applying the transaction. Invisible edits
  must be impossible; this is Vim's behaviour for editing a
  closed fold (the fold opens) and it makes programmatic
  replace-all inside folds safe rather than spooky.
- External selection installs (`SetSelections`, the capi
  selection exports) landing on hidden lines snap to the header
  the same way — one choke point in `Editor` (`clamped` gains
  the fold snap), not per-call-site patches.
- `Editor::reveal_line(line)` (manual-open every closed fold
  enclosing `line`; exactly `zv` at that line) is the public
  escape hatch used by find/jump paths (§4.3).

## §4 Motion semantics: one shared model

### 4.1 The shared input and the classification

All three motion sites consume `hidden_lines: &[Range<usize>]`
(logical lines, sorted, disjoint, only *outermost* closed folds
contribute — a closed inner fold inside a closed outer adds
nothing). With an empty slice every function below must reduce
to today's behaviour bit-for-bit; that is a proptest gate (§8),
not a hope.

Every motion falls in exactly one class:

- **Class A — visible-line stepping.** The motion counts
  *displayed* lines; a closed fold is one step. `j`/`k`, editor
  `Up`/`Down`, `+`/`-`/`_` (`NextLine…`/`PrevLine…`/
  `DownLines…`), counted `$`/`g_`'s line descent, `<C-d>`/`<C-u>`
  & friends insofar as they route through `move_down`/`move_up`,
  `H`/`M`/`L` (§4.4), and uncounted `G` (last *visible* line if
  the file's last line is hidden — its header).
- **Class B — open-on-land** (Vim's default `foldopen` subset
  `{search, percent, mark, undo}`): search landings (`/`,`?`
  accept, `n`/`N`, `*`/`#` family, editor find-next/prev), `%`
  (both bracket and counted-percent forms), marks (`` `x `` and
  `'x`, including `''`/`` ``), and undo/redo cursor restore.
  These compute their logical target exactly as today, then call
  `reveal_line(target_line)` before resting. This is also what
  `zv` does, which is why the shipped ideavimrc `n`/`N` mappings
  (ending in `zv`) keep working: after class-B opening, their
  `zv` is a no-op.
- **Class C — logical compute, snap on landing.** Everything
  else: counted `gg`/`G` (count is a *logical* line number, as in
  Vim), `:{line}` / ex goto, paragraphs `{`/`}`, sentences,
  sections `[[` etc., word motions `w`/`W`/`b`/`B`/`e`/`E`/`ge`/
  `gE`, text-object-adjacent landings, `gj`/`gk` if they ever
  land. If the computed target line is hidden, the cursor rests
  on the enclosing fold's header line instead (first non-blank
  or column rules then apply on the header), and the fold stays
  closed — Vim's behaviour without `foldopen=jump`. Word motions
  need one refinement (§4.2) so a fold does not become a wall
  words cannot cross.

Two Vim `foldopen` members are deliberately not class B in v1,
both documented deviations: `hor` (horizontal motion on a closed
fold's header opens it in Vim when moving onto/past the fold
text — here `h`/`l` on a header just move on the header), and
`block` (visual-block extension opens folds — §4.5 chooses this
one *in*, implemented in the visual layer not the motion layer).
`insert` is not in Vim's default either; entering Insert on a
header edits the header, and §3.4's edit-opens-fold covers the
rest.

### 4.2 Where each engine changes

**`kestrel-editor::movement`.** The existing pure functions and
`apply_motion` do not change signature. A sibling
`apply_motion_folded(text, pos, motion, goal, hidden)` implements
class A for `Up`/`Down` (step to the next/previous visible line:
repeatedly apply `move_down`/`move_up`, skipping lines in
`hidden`, goal column threaded exactly as today — implement by
line-index walking over `hidden`, not by looping single steps,
so a 10k-line fold is one range skip) and class C for the rest
(compute via `apply_motion`, then snap). `Editor::apply_move`
calls the folded variant when `hidden_lines()` is non-empty and
today's function otherwise — the hot no-fold path is untouched.
Editor `Motion` has no class-B members (no search/marks in that
enum); editor find (§4.3) covers class B for the non-Vim path.

**`kestrel-vim::motion`.** `MotionContext` gains
`pub hidden_lines: Vec<Range<usize>>` (default empty; every
existing test constructs contexts that mean "no folds" and keeps
passing). The `Engine` gains two helpers —
`step_visible_lines(from_line_start, delta) -> line_start` and
`visible_line_at_offset` — built on binary search over
`hidden_lines`, and the existing `move_down`/`move_up` call
sites in `dispatch` split by class:

| Dispatch arm (today's `move_down`/`move_up` users) | Class |
|---|---|
| `Down`, `Up`, `NextLineFirstNonBlank`, `PrevLineFirstNonBlank`, `DownLinesFirstNonBlank`, `LineEnd`/`LastNonBlank` count descent | A |
| `FirstLine`/`LastLine` **counted** | C (logical target, snap) |
| `LastLine` uncounted | A |
| `MarkToLine`, `MarkToExact` | B (motion returns logical target; opening is state.rs work — see below) |
| `Percent` counted | B (same split) |

`apply_motion` stays pure and fold-*reading* but never
fold-*writing*: class B's *opening* is a state change, so it
lives in `state.rs` where all state changes live. The motion
layer only needs `hidden_lines` to avoid *failing* differently:
e.g. `%` bracket matching scans text including hidden lines
(correct — the match may be inside the fold; landing opens it).
Paragraph/section/sentence/word engines are untouched; class C
snapping is a post-step in `dispatch`'s caller-visible result:
if the resulting byte's line ∈ `hidden_lines`, replace with the
header line start through the same first-non-blank/column rules
the arm would have used. Failure semantics are preserved: a
motion that fails today (`j` on the last visible line) fails on
the last *visible* line (`target == current` check computed in
visible space for class A).

Word-motion fold crossing (class C refinement): a forward word
step whose logical landing is hidden does not stop at the header
(that would make `w` from above a fold land *backwards*-feeling
on the header and never progress past). Rule: discard the
hidden landing, move the scan origin to the first char of the
first visible line after the fold (`end_row + 1`), and apply the
step once more from there; repeat while the landing stays
hidden (adjacent folds), with the repetition *not* consuming
count beyond the original step. Backward is symmetric (origin =
last char of the header line, step again). This is a small loop
around the existing single-step functions in
`counted_word_motion`, not a rewrite of the classifiers, and it
matches Vim's observable behaviour (words inside a closed fold
do not exist for `w`/`b`).

**`kestrel-vim::state`.** `VimState` gains a `FoldState`
snapshot + the class-B hooks:

- `do_z_fold` applies the action to the snapshot immediately
  (so later keys in the same feed step over the just-closed
  fold) and still pushes `VimEffect::Fold` (§5.3).
- After any class-B landing — one choke point where cursor moves
  commit (`complete_motion` and the search-accept /
  `do_search_repeat` / undo-redo cursor restores) — if the new
  cursor line is hidden per the snapshot, `reveal_line` it.
  The choke point checks the *motion that just ran*: class-B
  `Motion` arms and search landings reveal; class-C arms rely on
  the motion layer's snap and must not also reveal. Keep the
  class test next to the `Motion` enum as
  `fn opens_folds_on_land(Motion) -> bool` so the table above is
  code, not comments.
- The snapshot's `hidden_lines` is what gets copied into
  `MotionContext` before each motion application. `VimState`
  rebuilds that copy when its snapshot `version` changes (cheap
  `Vec` clone per change, not per keystroke).
- Cursor clamps (`set_cursor`, bridge `reclamp_vim_cursor`)
  additionally snap a hidden landing to the header, mirroring
  §3.4 on the Vim side — belt and braces, since `VimState` can
  be driven without an `Editor`.

**Bridge (`crates/vim/src/bridge.rs`).** Two syncs, both riding
existing ones so no new fast-path hazards appear:

- `sync_from_editor`: after the existing version checks, if
  `editor.fold_state().version != bridge.synced_fold_version`,
  clone the editor's `FoldState` into the `VimState` snapshot
  (ranges are editor-authoritative; a reseed's cleared state
  propagates the same way since reseed bumps the fold version). On
  the slow text-changed path where `VimState::new` rebuilds the
  engine, install the same editor snapshot into the fresh state after
  carrying the Vim configuration over; the fast path must also do the
  snapshot check when only fold state changed (no buffer version
  bump).
- `apply_to_editor`: after the text/selection sync, on **both** the
  fast and slow paths, if the Vim snapshot's closed-state (manual map
  + foldlevel + enabled) differs from the editor's, write it back via
  `Editor::adopt_fold_closed_state(manual, foldlevel, enabled)`
  (ranges are *not* written back — the Vim side never invents
  ranges; keys in its manual map are editor-issued anchors,
  valid because text was just synced). Then the editor's §3.4
  snap runs as part of adoption, and any resulting cursor move
  reaches Vim on the next feed through the existing external-
  cursor adoption. `synced_fold_version` updates in both
  directions; the fold clone is O(F) and happens at most once
  per fold change, never per motion-only feed (the #410 fast
  path checks the version counter first).

`apply_vim_to_editor` (stateless counterpart) does the same
write-back unconditionally, matching its current always-diff
contract.

### 4.3 Search, `n`/`N`, and `zv` interplay

- `/pattern<CR>`, `?`, `n`, `N`, `*`, `#`, `g*`, `g#`: class B.
  `do_search_repeat` and the search-accept path reveal the match
  line in the snapshot before the cursor rests. Incsearch
  preview does *not* open folds while typing (Vim only opens on
  accept); the preview cursor may sit on a header via snap.
- Editor find (`crates/editor/src/find.rs` via capi
  `kestrel_editor_find_next`/`_prev` and `replace_next`):
  find functions stay pure over the rope; the capi layer calls
  `editor.reveal_line(match_line)` before installing the match
  selection. Find-*all*/count do not reveal (they don't move the
  cursor).
- `zv` itself: manual-open every closed fold enclosing the
  cursor line, in both engines through `reveal_line`. After a
  class-B `n`, the shipped mapping's trailing `zv` finds nothing
  closed and is a no-op, as in Vim.

### 4.4 `H`/`M`/`L`, scrolling motions, counts

`ScreenTop/Middle/Bottom` in `motion.rs` currently compute from
`viewport_top` (logical) + `page_lines`. With
`hidden_lines` in the context they walk *visible* lines:
`H` = `count`-th visible line from `viewport_top` (which
`frame_impl` now guarantees is a visible line, §1.6), `L` =
`count`-th visible line up from the viewport's last visible
line, `M` = the middle visible line. `screen_motion` is the one
function to change. `zt`/`zz`/`zb` (`do_z_scroll`) and the
scrolloff adjustment operate on `viewport_top` as a logical line
and continue to: their arithmetic moves by logical lines around
the cursor; the *status JSON* `viewport_top` the shell adopts
for engine-driven scrolls is converted by capi to a display row
at the same place §1.6 converts the other direction. (For the
current shell pin this is approximate exactly when folds are
closed — the same class of approximation wrap already has,
documented at `set_viewport_top`.) Counts on class-A motions
count visible steps (`3j` over two closed folds lands three
displayed lines down); counts on `gg`/`G`/`%` stay logical
targets. `<C-d>`/`<C-u>` half-page moves count visible lines
(they are screen motions).

### 4.5 Visual mode and operators over folds

- Visual extension uses the same motion engine, so `Vj` steps
  visible lines and a charwise `v` selection's *char range*
  naturally spans hidden text once the cursor passes the fold —
  operators then act on the full range, hidden lines included.
  That is Vim behaviour and needs no code beyond the motion
  classes.
- **Linewise operator expansion (the `dd`-on-a-fold rule):** any
  linewise range that intersects a closed fold expands to cover
  the whole fold. Concretely `dd`/`yy`/`cc` on a closed header
  delete/yank/change *all* the fold's lines; `dj` from the line
  above a fold takes that line plus the entire fold. Implement
  at the one place linewise ranges materialize
  (`linewise_range` call sites and `range_for_motion`'s
  `MotionEffect::Linewise` arm in `operator.rs`): after
  computing the line range, grow it over any closed fold it
  touches, using the snapshot. After a deleting operator, the
  fold's anchor collapses under §3.2 remapping and drops at
  reconcile; the register holds the fold's real lines, and `p`
  pastes them back as ordinary lines (no fold is recreated —
  correct, Vim-like: the reparse re-derives a fold there if the
  syntax still forms one, in level-default state).
- Charwise operators on a header (`dw`, `ciw`, `x`…) act on the
  header text only; their ranges cannot enter hidden text
  because their motions class-C snap/skip per §4.2. `D`/`C` on a
  header change to the header's line end, not the fold's end.
- Visual **block**: if a block selection's line span would
  include hidden lines, the folds covering them open first
  (`foldopen=block`, accepted from Vim's default set) — checked
  where `visual.rs` materializes block segments. v1 does not
  attempt column operations against still-hidden lines.
- Text objects (`ap`, `a{`, …) compute on logical text as today;
  operating with one that selects into a fold is an edit, so
  §3.4 opens intervening folds at apply time on the editor
  side, and the Vim snapshot gets the same via write-back. The
  selection is not snapped (objects are ranges, not landings).

### 4.6 Clicks and other external landings

Core does no hit-testing (§Ground truth). The contract for
external landings is therefore: (a) any selection installed into
`Editor` snaps per §3.4, so a stale shell clicking "through" a
fold lands on the header, never inside hidden text; (b)
`kestrel_editor_set_selection_line_col` keeps *logical* line
semantics and additionally reveals that line (jump-to-error
must show the error — it is a programmatic jump, class B by
analogy); (c) true click correction needs the shell to map
display rows via §1.4 — shell slice S (§7), named not done.

## §5 Foldlevel model

### 5.1 Levels and effective state

`level` is nesting depth among installed ranges (outermost 1),
computed at install (§2.1) and capped at `FOLD_LEVEL_ALL_OPEN` (99).
A fold is closed iff `enabled && (manual[key] ?? level > foldlevel)`.
`foldlevel` is an `i32` clamped to `0..=FOLD_LEVEL_ALL_OPEN` whenever
set by `zm`/`zr`/`zM`/`zR`/options; the open-all default is the stored
value `99` (`FOLD_LEVEL_ALL_OPEN`), not `i32::MAX`, so `:set foldlevel?`
echoes a sane number and `zr`/`zm` arithmetic stays bounded.

Decisions:

- **Default: everything open on open (deliberate deviation).** New
  buffers start with `foldenable = true` and `foldlevel = 99`
  (`FOLD_LEVEL_ALL_OPEN`), so no installed syntax fold closes until
  the user types a fold command or sets `foldlevel`. Stock Vim
  defaults `foldenable` on but `foldlevel` 0, which would make syntax
  folds appear closed the moment a language installs — that would
  change every existing buffer's frame on open, which this design
  explicitly avoids. The 99 default matches the way highlighting
  exists today without surprising users with pre-folded files, and
  keeps the shipped ideavimrc `zv` mappings meaningful without a
  first `:set foldenable`. No separate `foldlevelstart` option in v1:
  buffer-open applies `foldlevel` directly; a user who wants files to
  open folded sets `foldlevel=0` in their ideavimrc and gets it.
- `zm`/`zr`: `foldlevel -=/+= count.unwrap_or(1)`, clamped to
  `0..=FOLD_LEVEL_ALL_OPEN`, then **clear `manual`** (so `zm` visibly
  closes more everywhere and is not blocked by a stray earlier `zo`;
  whether Vim preserves manual opens across `zm`/`zr` is flagged in
  §11). `zM`: `foldlevel = 0`, clear manual. `zR`: `foldlevel =
  FOLD_LEVEL_ALL_OPEN`, clear manual.
- `zx`: clear manual, then reveal cursor line. `zX`: clear
  manual only.
- `zc`: close the innermost *open* fold enclosing the cursor
  line (a fold on its header line counts as enclosing it for
  all `z` targeting), repeated `count` times outward. `zo`:
  open the outermost *closed* enclosing fold, `count` times
  inward. `za`: if the innermost enclosing fold is closed, open
  it (one level); else close the innermost enclosing fold;
  `count` repeats the toggle decision that many levels deep.
  `zC`/`zO`: close/open every enclosing fold **and every fold
  nested inside the outermost target**. `zA`: toggle the
  outermost enclosing fold and apply the same resulting state
  recursively to its nested folds. All write `manual` entries —
  including when the written state equals the level default,
  because a later `zm` must be able to override a `zo` (and
  `zx` must be observable). Cursor on a line in no fold: no-op
  (Vim beeps; the effect still emits).
- `zv`: `reveal_line(cursor_line)` — manual-open every closed
  enclosing fold.
- All of the above are no-ops when no ranges are installed or
  `enabled == false` for *visibility*, but state writes still
  record while disabled (Vim keeps fold state under
  `nofoldenable`; re-enabling applies it). `hidden_lines()`
  returns empty while disabled regardless.

### 5.2 Options plumbing

`VimOptions` gains `foldenable: bool = true` and
`foldlevel: i32 = 99` (`FOLD_LEVEL_ALL_OPEN`), parsed by `:set`
(`foldenable`/`nofoldenable`/`foldenable!`, `foldlevel=N`/
`foldlevel?`, plus abbreviations following the existing
`options.rs` patterns). The bridge
syncs them into the editor beside `sync_display_options` —
`Editor::set_fold_enabled(bool)` and
`Editor::set_foldlevel(i32)` (the latter clears manual, as
`:set foldlevel` re-applies in Vim). Option changes made while
a `VimState` runs editor-less (pure `kestrel_vim_*` C path)
apply to its snapshot only; its folds still only emit effects
(there is no frame there to hide lines in — by design, that
path is the standalone engine the #827 tests pin).

### 5.3 Count in the effect

`VimEffect::Fold` gains `count: Option<NonZeroUsize>`:

```rust
Fold { action: FoldAction, line: usize, count: Option<NonZeroUsize> }
```

`do_z_fold` takes `self.count.take()` into it (deleting the
"carrying the count is follow-up work" comment). This is a
workspace-internal enum; exhaustive matches in capi get the new
field. The JSON grows additively:
`{"kind":"fold","action":"close","line":3,"count":2}` with
`"count":null` when absent — existing keys keep name, order,
and meaning, so a shell parsing the old shape is unaffected.
`crates/vim/tests/fold_effects.rs` updates its expectations
(the `counted_z_fold_consumes_its_count` test now also asserts
the count arrives). Effects continue to be delivered to the
shell verbatim even though the bridge also applies them:
#827's contract (shell *may* react — status flashes, telemetry)
is preserved; the shell must simply not *also* try to fold.

## §6 WrapMap interaction and performance

Composition order is logical lines → fold visibility → wrap
segments, always in that direction (folds are a property of
lines, wrap of pixels):

- `WrapMap` is **not modified**. It keeps mapping over all
  logical lines, its `apply_edit` splicing and `ensure_wrap_map`
  / `resync_wrap` lifecycle untouched. Hidden lines' segments
  sit unused in the map while folded — memory O(total segments)
  as today.
- The display map (editor-owned, beside `wrap_map` in `view.rs`
  concepts) has two implementations behind one interface
  (`logical_line_for_display_row`, `display_row_for_logical_line`,
  `display_row_count`, row iteration for `visible_rows`):
  - *Unwrapped:* pure arithmetic over `hidden_lines()` —
    `display_row(line) = line - hidden_before(line)`;
    inverse by binary search. No allocation, O(log F) per query.
  - *Wrapped:* a lazily built prefix cache
    `Vec<usize>` of cumulative display rows per visible logical
    line, consulted with binary search. It is built only when
    wrap is on **and** `hidden_lines()` is non-empty; with no
    hidden lines the frame takes today's `WrapMap` path
    verbatim. Invalidation key: `(FoldState::version,
    wrap_generation, buffer.version())` where `wrap_generation`
    is a counter bumped at the existing wrap mutation sites
    (`ensure_wrap_map` rebuild, `resync_wrap`, undo-step
    resync, `set_font_size` drop, reseed). Rebuild is O(visible
    lines) of integer adds over `WrapMap::row_count_for_line` —
    for 100k lines that is well under the existing cold
    wrap-build, and it happens on the first frame after a change
    that already implies user-visible churn (edit, resize, fold
    toggle), never per scroll frame.
- `visible_rows` keeps both existing fast paths when
  `hidden_lines()` is empty (wrapped: today's segment walk;
  unwrapped: today's #327 streaming pass). With hidden lines,
  the unwrapped path streams logical lines in the gaps between
  hidden ranges intersecting the viewport (one
  `for_each_line_in_range` per gap), so shaping stays
  O(viewport). The wrapped path walks display rows through the
  prefix cache into `(logical_line, segment)` pairs.
- Per-frame cost with folds closed: O(viewport + log F) — no
  O(document), no O(F), no allocation beyond the existing
  `rows: Vec<VisibleRow>` and the viewport-sized `FrameInfo`.
  The hard rule from the brief, restated as a review gate: no
  slice may introduce a per-frame loop over lines, folds, or
  spans outside the viewport. The per-*commit* costs (fold query
  over the tree, install sort, anchor suffix shift) are the
  same class the highlight path already pays and are benched in
  §8, not hidden.
- One subtlety for slice 3: `frame_inner`'s highlight sweep
  assumes ascending buffer offsets across rows; visible rows
  remain in ascending logical order under folding, so the sweep
  is untouched. Selection-rect and caret loops key off
  `rows` slots, also untouched in shape.

## §7 Implementation slices (only after Wonder/Will review)

None of these PRs start until this design PR is reviewed/accepted. Each
slice is a separate PR stacked on the previous one, stays within
`CONTRIBUTING.md`'s ~500-line guideline where practical (if a slice
exceeds it, split before coding, do not grow the slice), touches only
the named files/crates, and includes the tests named. Every slice must
pass `cargo fmt --all --check`, `cargo clippy -p <touched crates>
--all-targets -- -D warnings`, and its listed tests; the final core
slice runs the full workspace gate. The no-fold equivalence rule is a
gate on every slice: with no closed folds, frames and motions must be
bit-identical/behaviour-identical to `main`.

1. **Slice 1 — pure fold model in `kestrel-editor`.**
   Add `crates/editor/src/fold.rs` (`FoldKey`, `InstalledFold`,
   `FoldState`, `FOLD_LEVEL_ALL_OPEN`, normalization/laminarize/level/
   reconcile, pure `apply_action`, `remap_edit`, `hidden_lines` cache,
   `reveal_line`, `adopt_fold_closed_state`), move the `FoldAction`
   definition here, re-export from `kestrel_vim::state`, and wire
   `crates/editor/src/lib.rs`. No `Editor` integration yet.
   Tests: unit + proptests for laminar/sorted levels, disjoint hidden
   ranges, every `FoldAction` with/without counts and disabled state,
   edit remapping and exact-key reconciliation, nested/deleted
   boundaries. Gate: `cargo test -p kestrel-editor` and
   `cargo test -p kestrel-vim --test fold_effects` (existing effect
   tests pass through the re-export); clippy both crates; no behaviour
   change.
2. **Slice 2 — Editor ownership, lifecycle, cursor invariant.**
   In `crates/editor/src/view.rs` and `frame.rs` (`clamped`): add
   `Editor` fold fields/methods from §1.4, `after_transaction` remap
   hook called from `apply_edit` and `apply_step` (undo/redo), edit
   that would touch hidden text opens covering folds first,
   selection snap, `reseed` clear, `set_fold_enabled`/`set_foldlevel`,
   `adopt_fold_closed_state` (including §3.4 snap).
   Tests: remap through `handle` + undo/redo; hidden-edit opens fold;
   external selection snap; reseed clears; disabled hides nothing;
   no-fold fast path unchanged. Gate: `cargo test -p kestrel-editor`
   (including robustness proptests); clippy; no frame API changes yet.
3. **Slice 3 — display map, hidden-row frame, placeholder, `FrameInfo`.**
   In `crates/editor/src/view.rs` and `frame.rs`: display map
   (unwrapped arithmetic; wrapped prefix cache keyed on
   `(FoldState.version, wrap_generation, buffer.version)`), bump
   `wrap_generation` at existing wrap mutation sites; `visible_rows`
   skips hidden lines; `VisibleRow`/`FoldRowInfo`; placeholder
   background rect + ASCII suffix; `FrameTheme` fields
   `fold_background`/`fold_placeholder`; gutter/relative numbers in
   display rows; selection rect extension over closed headers;
   `FrameInfo`/`last_frame_info`/display-row query APIs; `encode_frame`
   records `FrameInfo`. Update `frame.rs` unit expectations only where
   a new non-fold behavior is not expected (none should differ).
   Tests: unwrapped/wrapped fold frame primitives, placeholder/suffix
   and clipping, relative-number spacing, selection covers hidden
   span, caret never on hidden line, frame info row mapping, cache
   invalidation on edit/re-wrap/reseed, no-fold frame equals `main`
   baseline; proptest arbitrary fold ranges + viewport never emits
   hidden rows. Benches: run existing budgets in
   `crates/bench/budgets.toml` (`editor/frame_keystroke_60line_100k`,
   `editor/frame_keystroke_wrapped_60line_100k`,
   `editor/frame_cold_60line_100k`,
   `editor/frame_long_lines_60row_38kib`) and add fold-closed
   frame/scroll benches with budgets (see §8). Gate: editor tests +
   `cargo test -p kestrel-bench --benches` smoke + criterion numbers
   in PR; no `KDL1` wire change.
4. **Slice 4 — Editor movement and find over hidden lines.**
   In `crates/editor/src/movement.rs` and `view.rs`/`find.rs`: add
   `apply_motion_folded` / visible stepping for `Up`/`Down` and class C
   snapping; route `apply_move` only when `hidden_lines` non-empty;
   reveal on editor find-next/prev/replace-next landings (find-all /
   count stay non-moving). Tests: stepping over/into folds, goal
   column, no-fold proptest equals `apply_motion`, find reveal. Gate:
   editor tests + movement proptests + existing movement bench budget;
   clippy.
5. **Slice 5 — Vim options, fold state snapshot, actions, count.**
   In `crates/vim/src/options.rs` and `state.rs` (+ `crates/capi/src/
   vim.rs` effect encoding): parse/query/describe `foldenable` and
   `foldlevel`; `VimState` gains fold snapshot + `set_fold_state`/
   accessors; `do_z_fold` applies `FoldAction` to the snapshot
   immediately and pushes `VimEffect::Fold { action, line, count }`
   taking `self.count.take()`; JSON adds `"count"`.
   Tests: options parse/query/E518 unaffected; each `z…` action with
   counts changes snapshot state and emits count; disabled records but
   hides nothing; `fold_effects.rs` updated. Gate: `cargo test -p
   kestrel-vim` + capi vim tests; clippy.
6. **Slice 6 — Vim fold-aware motions, operators, visual.**
   In `crates/vim/src/motion.rs`, `state.rs`, `operator.rs`,
   `visual.rs`: `MotionContext.hidden_lines`; visible `move_down`/
   `move_up` replacement helpers; `screen_motion` visible walking;
   class A/C dispatch and class B `opens_folds_on_land`/reveal hooks in
   `complete_motion`, search accept, `do_search_repeat`, undo/redo
   cursor restore; word-motion fold crossing; linewise operator range
   expansion over closed folds; visual block opens covering folds;
   cursor clamp snap. Tests: class A/B/C motion table, `3j` across
   folds, `H/M/L` counts, `gg`/`G`, word motions across folds,
   search/`n`/`N`/`zv` shipped mappings, `%`/marks/undo reveal, `dd`/
   `dj`/`yy`/`cc` over closed folds, `Vj`, block visual, empty
   `hidden_lines` equals existing tests. Gate: vim tests + bridge
   proptest + capi vim sequence proptest/clippy.
7. **Slice 7 — Bridge + syntax fold refresh lifecycle.**
   In `crates/vim/src/bridge.rs`, `crates/capi/src/editor.rs`, and
   `crates/syntax/src/fold.rs`: two-way fold snapshot sync including
   `VimState::new` slow path and fold-only fast path; option/foldstate
   write-back on both `apply_to_editor` paths; `EditorState` fold fields
   (`manual_folds`, `syntax_folder`, `folds_dirty`, `folds_version`),
   `refresh_syntax_folds` after `refresh_syntax_highlights` in
   `frame_impl` with viewport logical-line conversion (§1.6), lifecycle
   on set/clear language, manual highlights, reseed; one-pass row
   counting in `lexical_folds` (same file, syntax lane).
   Tests: editor+Vim end-to-end `feed("zc")` hides rows and `zo`
   restores; `sync_from_editor`/`apply_to_editor` round trip incl.
   external edit reseed; refresh after initial parse, background
   commit, parse failure, Blood lexical; manual highlight interaction;
   languages without folds; `cargo test -p kestrel-vim` + capi editor/
   highlight tests + syntax tests; benches `syntax/fold/ranges_1k_lines`
   and add a lexical fold bench/budget. Gate: these crates green +
   bench smoke; no flags/wire change.
8. **Slice 8 — C ABI surface, header, contract docs.**
   In `crates/capi/src/editor.rs` / generated
   `crates/capi/include/kestrel.h` / `ARCHITECTURE.md` / `README.md`
   docs link: add `kestrel_editor_frame_info`,
   `kestrel_editor_display_row_count`,
   `kestrel_editor_logical_line_for_display_row`,
   `kestrel_editor_display_row_for_logical_line`,
   `kestrel_editor_fold_action`, `kestrel_editor_set_fold_ranges`
   (count 0 clears/returns to syntax) with rustdoc; regenerate header
   via cbindgen 0.28 per `.github/workflows/ci.yml`; document the
   shell contract/versioning in `ARCHITECTURE.md` and the new doc under
   docs index in `README.md`.
   Tests: `header_hygiene`, C ABI tests for every new export
   (null/error/status, JSON shape pre/post frame, mapping round trips,
   manual ranges vs syntax refresh, `fold_action` spellings + counts,
   existing `frame`/`vim_fold_effect_through_editor_c_abi` unchanged),
   full workspace gate (`cargo fmt --all --check`, clippy workspace,
   `cargo test --workspace`, bench smoke). Gate: all green; old frame
   blob byte-identical in no-fold fixture cases.

**Slice S — shell adoption (out of scope for `kestrel-core`; named here).**
The Swift shell reads `frame_info` after each frame: uses
`total_display_rows` for scrollbar extent, `anchored_first_row` to
adopt a stable viewport after a fold change, and
`logical_line_for_display_row`/`display_row_for_logical_line` for
click/gutter/scroll mapping instead of its own `y → first_row + row`
math; it must not attempt to hide lines or fold itself. The old shell
pin remains functional without this: it draws the header + suffix
blob; only scrollbar extent and click mapping are approximate while a
fold is closed. Named here so core's additive contract has an owner;
not part of the #741 core implementation PRs.

## §8 Test plan and benchmarks

### Test matrix

- **Pure model (slice 1):** `FoldState::install` arbitrary ranges
  (including crossing/duplicate/out-of-range/one-line) always yields
  sorted, laminar, level-labelled folds, disjoint hidden ranges, and
  no panic; every `FoldAction` with/without counts and disabled state;
  exact-key reconciliation keeps/drops manual entries as specified;
  `remap_edit` matches an independent char-offset model for insert,
  delete, replace at boundaries, inside folds, and across folds;
  `reveal_line`/enclosing lookups on nested folds.
- **Editor invariants (slice 2):** no selection endpoint on a hidden
  line after every entry point (`handle`, undo/redo, `SetSelections`,
  fold action, install, foldlevel, re-enable, reseed); editing hidden
  text opens covering folds before the edit; key remap through
  `Editor::handle` and undo/redo; reseed clears ranges/overrides/state;
  no-fold command paths are byte-identical.
- **Frame (slice 3):** unwrapped and wrapped frames with closed nested
  folds, a fold at viewport start/end, fold spanning viewport, header
  at parse boundary, long header clipping suffix, CRLF/Unicode lines,
  multi-cursor carets and selections over folds, relative/absolute
  gutter numbers, resize/re-wrap/font change invalidation, no hidden
  row shaped/painted; `FrameInfo` row mapping and `anchored_first_row`
  across toggles; no-fold frame bytes unchanged vs baseline; proptest
  frame never emits hidden logical lines and never allocates O(F).
- **Motions (slices 4/6):** class A/B/C table; empty `hidden_lines`
  proptest equals existing motion results; `j`/`k`/`3j` across folds;
  `H`/`M`/`L` with counts and wrapped approximation documented;
  `gg`/`G`/counts; `w`/`b`/`e`/`W`/`B`/`E` crossing folds; `f`/`t`
  and `%`; marks and `''`/`` `` ``; `/`/`?`/`n`/`N`/`*`/`#`/`g*`/`g#`
  including shipped ideavimrc `zv` mappings; `C-d`/`C-u`, `zt`/`zz`/
  `zb` and scrolloff; `dd`/`dj`/`yy`/`cc`/`p` around folds; visual
  char/line/block; text objects touching folds; insert/escape on
  header; undo/redo restoring cursor into a fold.
- **Lifecycle / C ABI (slices 7/8):** initial sync parse → folds
  installed on first frame; background reparse commit updates ranges
  while preserving closed keys; parse failure keeps shifted ranges and
  retries; net-zero edit fast path; language switch/clear, manual
  highlight install, manual fold ranges (count 0 resets), reseed,
  `replace_bytes`; `kestrel_frame` old shell shape untouched;
  new exports' JSON/string ownership, null/NaN/invalid arguments,
  invalid `fold_action` spelling → `InvalidArgument`; cbindgen header
  hygiene C compile; no-fold `kestrel_frame` fixture byte-identical.
- **Shell parity/regression:** existing `crates/vim/tests/
  vim_shipped_config_parity.rs`/`ideavimrc.rs` mappings still pass;
  capi editor/vim sequence proptests with folds injected do not panic
  or put cursors on hidden lines.
- **Fuzz/proptest additions:** proptest over arbitrary `FoldRange`
  slices for install/remap/frame bounds; existing syntax parser fuzz
  already covers fold queries. The new C ABI setters only take row
  integers, so bounds/overflow are covered by proptest + explicit
  extreme-value tests rather than a new binary parser target.

### Benchmarks (CONTRIBUTING gate for frame/edit paths)

Existing `crates/bench/budgets.toml` entries that must stay within
budget and are included in slice 3/4/7 PRs:
`editor/frame_keystroke_60line_100k`,
`editor/frame_keystroke_wrapped_60line_100k`,
`editor/frame_cold_60line_100k`, `editor/frame_long_lines_60row_38kib`,
`syntax/fold/ranges_1k_lines`. Add criterion benches and budgets for:
closed-fold frame (unwrapped and wrapped) on the 100k-line fixture,
fold toggle + edit remap on 100k lines with many folds, and a
fold-closed motion/scroll sweep. Budgets are set from measured
developer means with the repo's usual generous CI headroom (see
`crates/bench/README.md`); the PR must report before/after numbers.
Gate rule: per-frame work with folds closed stays O(viewport + log F),
no per-frame O(F)/O(document) scan; per-commit fold query/install costs
are reported separately from frame budgets.

## §9 Persistence and out of scope

### Persistence

v1 fold state is **in-memory per `Editor` only**:

- The authoritative `FoldState` belongs to the `Editor`; `VimState`
  snapshots are transient bridge copies. Nothing is written into the
  file, `kestrel-settings` layers, recovery data, or session/shell
  storage by this design.
- `Editor::reseed` (including `kestrel_editor_replace_bytes` external
  reload and `reseed` from programmatic replace) clears ranges, manual
  overrides, foldlevel/enabled overrides and stale syntax state; a
  freshly opened buffer starts all open at option defaults.
- A file closed and reopened starts all open again unless the user's
  ideavimrc sets `foldlevel=0` (or another level), which is re-read as
  ordinary Vim options; manual `zc`/`zo` state is not restored. This
  matches the scope of #741's core slice and avoids inventing a
  cross-session storage format/identity rule not requested by the
  issue. If session restore later wants folds, it needs a file-path +
  content/byte-anchor persistence format, listed in §11.

### Out of scope for v1 (see also Goals/non-goals)

- `foldmethod=marker`, `foldmethod=indent`, `foldmethod=expr`,
  `foldmethod=diff`; `foldlevelstart`; `foldtext`/`foldcolumn`;
  horizontal scroll `foldopen=hor`; `foldopen=insert`; fold commands
  in undo history or dot-repeat; per-window fold views; diff folds;
  folding inside `kestrel-render`; shell hit-testing or shell fold
  ownership; persistent fold state across relaunch; fold-specific
  visual chevrons/gutter glyphs; arbitrary fold creation from user
  commands (only syntax/lexical ranges and programmatic C-Abi range
  install are in scope).

## §10 Editor-owned shell contract and versioning

"Editor-owned" means, concretely:

- **Core decides and stores what is folded.** Language installs drive
  `FoldRanges`; editor owns `FoldState` (ranges, levels, manual
  overrides, foldlevel, enable). Vim `z…` commands mutate that state
  through the shared pure transition; the shell never owns fold state.
- **Core hides rows.** `Editor::frame` omits hidden lines, emits the
  closed header line plus a background rect and ASCII suffix inside
  the existing `KDL1` blob, and computes selection/caret/gutter
  geometry only over visible rows. The shell draws the blob verbatim;
  no wire-format change and no shell code needed to hide a line.
- **Core makes motions fold-aware.** Editor motions, Vim motions,
  search/find landings, operators/visual, and cursor clamps all consult
  the same hidden-line view; the shell passes logical/UTF-16 positions
  as today and never feeds a hidden-line cursor.
- **Core returns additive coordinate metadata.** `FrameInfo` JSON +
  display/logical row mapping exports let the shell convert its
  `first_row`, scrollbar extent, clicks, and scroll anchoring. The
  shell's old `first_row` scroll offset remains accepted; with no
  closed folds every value/meaning matches today. After a fold change,
  the shell reads `anchored_first_row` to keep the same logical line
  under the top of the viewport (old pin may momentarily show a
  clamped equivalent frame but remains valid to draw).
- **Effects remain additive notifications.** `z…` commands still
  produce `VimEffect::Fold` / `{"kind":"fold","action":…,"line":…,
  "count":…}` for shell telemetry/status/optional UI, but the shell
  must not also fold/hide anything; core is authoritative.
- **Explicit shell escape hatches are optional and additive.**
  `kestrel_editor_fold_action` / `kestrel_editor_set_fold_ranges`
  exist for menus, gutter clicks, and tests; if the shell does not call
  them, Vim feed and language refresh still drive everything.

Versioning/compatibility rules:

- `KDL1` stays version 1; no primitive/field reorder or removal. The
  placeholder uses existing Rect/GlyphRun primitives with default
  colors chosen so an old shell renders a readable header.
- All new C functions are additive; no existing C signature changes.
  `kestrel_editor_vim_set_viewport_top` remains logical-line based and
  its rustdoc says so. `FrameInfo` JSON fields are additive only;
  future fields may be added, existing keys keep names/order/meaning.
- `crates/capi/include/kestrel.h` is regenerated with cbindgen 0.28 and
  `header_hygiene` must compile it in the same slice (CI `capi-header`
  job checks freshness).
- `Viewport::first_row`'s documented meaning changes from
  mode-dependent (logical line vs wrap row) to the unified display row
  space; with no closed folds the numbers are identical, and the shell
  contract in §1.6/§10 is how a shell updates its scrollbar/click math
  when folds exist. This is the only intentional semantic
  reinterpretation in the design and is explicitly flagged in §11.
- Shell rollout is two-safe-step: ship core (old shell pin still renders
  correct blob, approximate scrollbar/click only while folds closed),
  then shell slice S consumes `FrameInfo`.

## §11 Open questions for Wonder/Will review

These are the points where this document picked a position to be
concrete; please confirm or redirect before slice 1 starts:

1. **`zm`/`zr` and manual overrides.** This doc clears `manual` on
   `zm`/`zr`/`zM`/`zR`/`zx`/`:set foldlevel` so level changes take
   effect globally. Does Vim/Neovim preserve exempt manual opens/closes
   across level changes? If yes, should we match Vim exactly (keep
   manual overrides and apply foldlevel only to non-manual folds), or
   keep the simpler clear rule? **Current choice: clear; flag if
   parity is required.**
2. **Default foldlevel/foldenable.** Proposed `foldenable=true`,
   `foldlevel=99` (all open on open, deliberate deviation from stock
   Vim's `foldlevel=0` closed syntax folds) to preserve today's frame
   and avoid a first-frame visual change. Confirm this product default
   or choose Vim-style folded-open behavior.
3. **`Viewport::first_row` semantic unification.** Proposed display-row
   space in both wrap modes. It is bit-identical with no closed folds
   but changes the documented interpretation once folds exist; confirm
   the shell can adopt `FrameInfo`/`anchored_first_row` and that no
   ad-hoc shell math assumes the old mode-dependent meaning.
4. **Placeholder visual/content.** ASCII `  ... N line(s)` suffix,
   `fold_background` default `current_line` value,
   `fold_placeholder` default `gutter_foreground` value, no chevron in
   v1, suffix on last wrapped segment, clipped when header wider than
   viewport. Confirm text/colors or request a different placeholder.
5. **`FrameInfo` shape and JSON export.** One entry per produced
   display row (viewport-sized) with `fold` on closed headers, plus two
   row-mapping exports; it does not send the full fold list for hidden
   areas outside the viewport. Is that enough for shell scrollbars, or
   should `FrameInfo` also include a compact fold summary/hidden ranges?
6. **Exact-anchor reconciliation vs fuzzy matching.** Exact
   `FoldKey {start_byte,end_byte}` remapped per edit; unmatched manual
   overrides are dropped when a node changes shape, so a structural edit
   inside a closed fold can reopen it once. Confirm this acceptable
   (Vim-like) vs attempting fuzzy overlap matching (rejected here as
   prone to haunted overrides after paste/refactor).
7. **Edit-opens-fold rule and selection rects.** Any edit transaction
   touching hidden text opens covering folds first; a selection spanning
   a closed fold paints its header rect to the clip edge. Confirm the
   programmatic replace-all behavior (opens folds silently) and visual
   look.
8. **Word-motion fold crossing.** Proposed skip-forward-past-fold loop
   so `w`/`b` travel through closed folds rather than sticking on the
   header. Confirm this matches expected Vim behavior for all
   `w`/`W`/`e`/`E`/`ge`/`gE` and counts (slice 6 test table).
9. **Programmatic C ABI surface scope.** Should
   `kestrel_editor_set_fold_ranges` / `kestrel_editor_fold_action` be
   public shell/plugin surfaces, or should shell only read `FrameInfo`
   and drive folds through Vim options/commands? Current design exposes
   them additively (also needed by tests); accept or reduce.
10. **Fold `count` in effect JSON.** Adding `"count":number|null`
    (action strings unchanged) is additive; confirm shell tolerates the
    new key/field and `count` semantics (None vs 1) match expectations.
11. **`foldlevel` arithmetic/level cap.** Levels capped at
    `FOLD_LEVEL_ALL_OPEN=99`; `zr`/`zR` clamp to 99; `:set foldlevel?`
    echoes 0..99. Confirm cap (extremely deep nesting >99 folds behaves
    as level 99) and no `foldlevelstart` in v1.
12. **Blood lexical folds.** Blood has no grammar; proposing lexical
    bracket folds by default via `fold_ranges_best_effort`/`lexical_folds`
    (plus one-pass perf fix). Confirm Blood should show folds before a
    grammar exists, or only syntax-query languages.
13. **Persistence.** Confirm v1 does not persist folds across
    close/reopen/reseed (in-memory only; options come from ideavimrc
    each session), or name a required session-persistence format in a
    follow-up.
14. **Slice order/size/review gates.** Confirm the 8-slice breakdown
    and whether `FoldAction` moving to `editor` (re-exported from
    `vim::state`) is acceptable public API, and whether any slice should
    be split further for the ~500-line rule.
15. **Performance budgets.** Confirm target fixture/benchmarks and
    that new `editor/frame_fold_*` budgets should be set from measured
    baselines in the slice PRs (no guessed ceiling), with frame work
    O(viewport + log F).
