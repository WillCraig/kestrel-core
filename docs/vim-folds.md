> Historical design record for issue #741 slices. Mentions of "proptest" below refer to the property tests that now run under tear-pbt; see [docs/tear.md](tear.md).

# Vim folds: editor-owned fold state (issue #741)

Status: **ACCEPTED DESIGN** (2026-12-17) — reviewed against current
`origin/main` by the Flash reviewer/master under Will's Dec 17 decision
("Kestrel merge/review can be handled by a DeepSeek Flash reviewer") and
revised with the review's contract fixes (§12). The slices in §7 are
released to implementation in order; this document itself changes no
Rust code. Will's decision (Dec 17, ~11:52 AM ET, issue #741):
"Editor-owned folds, full model — queue it." That ownership decision is
settled and is not relitigated here; everything below is the contract
the implementation slices execute against. §11 records the review's
resolutions of the previously open questions. Type sketches are
normative for names and shapes, not compilable excerpts.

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
(2026-12-17), not from the issue text, and re-verified for this
acceptance review on `origin/main` at `5cb236d` (the later #850/#851/
#852/#854 commits touch fuzz, lsp, vim-corpus tests and git only — none
of the editor/vim/capi/syntax paths below changed). The earlier WIP
verification was at `2e1b8a0`. Code line references use the files as
they exist at `04d9285`/`5cb236d`.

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

**Design decisions taken in this document** (accepted in the
2026-12-17 review; each is applied consistently across the sections
and slices; §11 records the resolutions):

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
   logical↔display row queries (all taking `width_points`, because
   wrapped display rows depend on width), `fold_action`, and
   `set_fold_ranges` are new Rust/C exports; existing signatures and
   JSON keys do not change. `kestrel.h` is regenerated with cbindgen.
5. **Fold sources in v1:** syntax fold queries from `kestrel-syntax`
   (`Folder::fold_ranges` for installed grammar languages), manual
   open/close state from `z…` commands and `foldlevel`, and an
   optional programmatic range installer (`set_fold_ranges`). Blood
   lexical folds are deferred (§2.2: Blood is not an installable
   language in capi today). No marker or indent fold methods in v1
   (§2.3, §9).
6. **Identity is exact byte anchors remapped per edit hunk.** Closed-state
   overrides live in `manual: BTreeMap<FoldKey, bool>`; unmatched keys
   are dropped at reconcile. Edits into hidden text open the covering
   fold first; no selection endpoint can rest on a hidden line (a named
   deviation from Vim's hidden-line cursor; §3.4). Multi-hunk edits
   (bridge diffs, replace-all, multi-cursor) remap per changed hunk,
   never across untouched text between hunks (§3.2).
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
    version: u64,                        // bumps on any change to ranges,
                                         // keys, levels, manual, level, enabled
                                         // (anything mapping/effective state reads)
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
    pub fn remap_edit(&mut self, replaced_bytes: Range<usize>, new_byte_len: usize,
                      line_delta: isize,
                      line_of_byte: &dyn Fn(usize) -> usize); // byte coords
    pub fn reveal_line(&mut self, line: usize);     // `zv` at a line
    pub fn adopt_fold_closed_state(&mut self, manual: BTreeMap<FoldKey, bool>,
                                   foldlevel: i32, enabled: bool); // bridge write-back
    // ... accessors: foldlevel, set_foldlevel (+ clear-manual variant),
    // enabled, set_enabled, version, max_level, ranges, manual, clear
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
behaves identically until the user actually closes a fold. After a
fold closes, the old shell still draws a valid, self-contained blob,
but its scroll offset now means a display row rather than a logical
line, so when a fold changes above the viewport its view position can
jump (until it adopts `anchored_first_row`), and its scrollbar extent
and click math are approximate. Shell slice S (§7) fixes all three by
consuming §1.4. This is the only reading under which "editor hides
lines" and "shell feeds back a scroll offset" can both hold: an offset
in logical lines cannot name a viewport whose first visible line the
editor chooses.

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
  tests stay valid); the display map derives folded row offsets from
  `WrapMap`'s O(1) per-line row offsets and cached per-hidden-range row
  totals (§6), never an O(visible-lines) per-edit scan.
- The `first >= end` clamping behaviour is preserved against
  `display_row_count(width_points)` instead of `line_count()` /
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
   **visible logical-line distance** to the cursor line: closed folds
   collapse to one visible line, while soft-wrapped continuation rows
   do not change the number (probed on Neovim 0.12.6 with closed folds
   and with `wrap`: next logical line shows `1` even when the cursor
   line wraps across several screen rows). It is therefore computed in
   fold-filtered logical-line space, *not* composed display-row space
   and not raw `logical_line` differences. (`gutter_number_text`
   currently takes a logical line; slice 3 computes the folded
   visible-line index and counts only rows where `is_line_start()`.)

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
    // All three row-mapping queries take the full viewport width in
    // points (gutter included, same argument as Viewport::width_points)
    // and ensure the wrap/display map at that width, like frame does.
    pub fn display_row_count(&mut self, width_points: f32) -> usize;
    pub fn logical_line_for_display_row(&mut self, row: usize,
                                        width_points: f32) -> Option<usize>;
    pub fn display_row_for_logical_line(&mut self, line: usize,
                                        width_points: f32) -> Option<usize>;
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
clicking "where that line would be" means. Out-of-bounds `row`/`line`
returns `None`. The width parameter is required because wrapped
display rows depend on the wrap width, which no standalone query can
guess; passing the same width as the shell's frame gives exact
round-trips. `frame_inner` stores the `FrameInfo` it just produced
(replacing the previous one); `rows` is bounded by `row_count` and
contains only produced rows, ascending by `display_row` (wrapped
continuation rows repeat `logical_line`, and a closed header's
`fold` info appears on every produced display row of that header line).
The allocation is viewport-sized like everything else in the frame
path. `Editor::frame`/`frame_with_theme` (via `frame_inner`) and
`encode_frame` all record it.

**C ABI (`kestrel-capi`, all new exports):**

```c
KestrelStatus kestrel_editor_frame_info(ed, KestrelString *out);        // JSON, below
KestrelStatus kestrel_editor_display_row_count(ed, float width_points, size_t *out);
KestrelStatus kestrel_editor_logical_line_for_display_row(ed, float width_points,
                                                          size_t row, size_t *out);
KestrelStatus kestrel_editor_display_row_for_logical_line(ed, float width_points,
                                                          size_t line, size_t *out);
KestrelStatus kestrel_editor_fold_action(ed, const char *action, size_t line, int64_t count);
KestrelStatus kestrel_editor_set_fold_ranges(ed, const size_t *start_rows,
                                             const size_t *end_rows, size_t count);
```

The three mapping exports take `width_points` (full viewport width
including the gutter, sanitized exactly like `kestrel_frame`'s
argument); null out-pointers return `InvalidArgument`, out-of-bounds
row/line returns `OutOfRange`. `kestrel_editor_frame_info` returns
the last frame's `FrameInfo` as one JSON object via the usual
core-owned `KestrelString`. Pre-frame (no `kestrel_frame` call yet)
it returns `Ok` with
`{"first_row":0,"row_count":0,"total_display_rows":0,"total_logical_lines":0,"first_logical_line":null,"last_logical_line":null,"anchored_first_row":0,"rows":[]}`.
Shape (additive for any future reader; today's shell never calls it):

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
values are clamped into `NonZeroUsize` (`0` → 1). `line` is a 0-based
logical buffer line, clamped to the buffer; if it names a hidden line
the action targets its enclosing closed fold (same as the cursor
invariant, §3.4). This export is the non-Vim command path (menus,
gutter clicks, keymap commands) and what the C ABI slice's tests
drive. `set_fold_ranges` installs manual fold ranges from 0-based,
inclusive `start_rows[i]..=end_rows[i]` line pairs (it constructs
`FoldRange`s with byte fields derived from the buffer's line starts,
then `Editor::set_fold_ranges` normalizes/clamps them; null arrays
with `count > 0` return `InvalidArgument`); `count == 0` clears
manual ranges (`clear_fold_ranges`) and returns the editor to
syntax-driven folds on the next refresh (`folds_dirty = true`). While
manual ranges are installed, capi's `EditorState` sets
`folds_manual = true` so `refresh_syntax_folds` does not overwrite
them until the next `kestrel_editor_set_language` to a grammar
language (which resets the flag and installs syntax folds), a
`count == 0` clear, or reseed. Unlike
`kestrel_editor_set_highlights`, this export does **not** clear
`syntax_language` or the syntax session, so highlighting and indent
keep working. Regenerate `crates/capi/include/kestrel.h` with
cbindgen in the same slice (`header_hygiene` tests compile it).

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

- `Editor` remembers the logical line that headed the last frame
  (its first produced row's `logical_line`, or `None` for an empty
  frame). Whenever `FoldState::version` changed since the last frame
  (toggle, install, level change, enable, remap/reseed), the next
  frame's `anchored_first_row` is the display row of that same logical
  line under the new fold state — or of its enclosing closed fold's
  header if the line is now hidden, or the clamped last display row.
  When the fold version is unchanged it equals the clamped
  `first_row`. Pre-first-frame: clamped `first_row`. The frame still
  renders from the shell-supplied `first_row` (the shell stays
  authoritative, per the existing #528 comment); `anchored_first_row`
  is the value the shell should adopt for a stable view.
- **The highlight viewport range is converted too.** `frame_impl`
  currently passes `viewport.first_row..+row_count` straight to
  `refresh_syntax_highlights` as logical lines; once `first_row` is a
  display row that highlights the wrong region whenever folds are
  closed above the viewport. Before `refresh_syntax_highlights`,
  `frame_impl` must resolve the viewport to logical lines using the
  display map at the frame's width/gutter (a new
  `Editor::viewport_logical_lines(&Viewport)` helper that ensures the
  wrap/display map, returning the logical-line range covered by the
  produced display rows, or the empty range when none). It passes
  that logical range to `refresh_syntax_highlights` (instead of
  `first_row..first_row + row_count`) and to any fold-related viewport
  logic. Because `refresh_syntax_folds` may
  install folds and change the mapping in the same frame, §2.2
  requires recomputing the range and re-running the (idempotent)
  highlight refresh before `encode_frame` if the mapping changed.
- `frame_impl` keeps using the shell's `first_row` for the blob, but
  the Vim sync stops feeding raw `first_row` to `set_viewport_top`:
  after `encode_frame`, it reads the fresh `FrameInfo` and calls
  `set_viewport_top(first_logical_line)` (the `Option` is `None` for
  an empty frame; pass 0/keep previous in that case). `set_page_lines`
  receives the number of **distinct visible logical lines produced in
  this frame** — the count of distinct `logical_line` values in
  `FrameInfo.rows` (equivalently rows with `is_line_start()`), which
  is *not* `last_logical_line - first_logical_line` when hidden lines
  lie between them and *not* `row_count` when wrap splits a line;
  fall back to `row_count` pre-first-frame. `MotionContext` keeps its
  logical-line units; §4 makes `H`/`M`/`L` walk visible lines from
  there. The explicit
  `kestrel_editor_vim_set_viewport_top(ed, line)` export keeps its
  current logical-line meaning — documented in its rustdoc so the
  shell does not pass display rows to it by mistake; `VimState`
  normalizes a hidden line passed to `set_viewport_top` to its
  enclosing closed fold's header so `H`/`M`/`L` always start from a
  visible line.
- A shell that reads `anchored_first_row` and adopts it after a
  fold change gets a stable view; a shell that doesn't (the current
  pin) gets a clamped frame but its view position can jump when a
  fold changes above the viewport (same caveat as §1.1).
  `viewport_top` in the Vim status JSON stays a logical line;
  `frame_impl`/status conversion maps a logical line to its display
  row through the same display map (hidden line → enclosing header).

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

1. Convert/clamp byte endpoints to buffer char coordinates and
   recompute `start_row`/`end_row` from the bytes via the buffer
   (`line_of_char(char_to_byte(..))`) rather than trusting the
   caller's row fields — a stale install against an edited buffer is
   normal (§2.2), and bytes are the identity. Drop ranges with
   `end_byte <= start_byte`, and drop ranges whose recomputed rows are
   single-line (`end_row <= start_row`).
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
bool`, `folds_version: Option<u64>` (committed syntax-tree version the
installed ranges describe).
`frame_impl` computes the logical viewport range from the display map
(§1.6), then calls `refresh_syntax_highlights` with it and
`refresh_syntax_folds(state)` immediately after (order matters:
highlights own the `poll_syntax_job` commit; folds read the result).

- **Manual ranges take precedence.** While `manual_folds` is true (set
  by `kestrel_editor_set_fold_ranges` with `count > 0`), the refresh
  is a no-op: manual ranges survive edits (anchors remap per §3.2)
  until `kestrel_editor_set_language` to a grammar language,
  `kestrel_editor_set_fold_ranges` with `count == 0`, or reseed.
  Manual highlights (`kestrel_editor_set_highlights`) drop the syntax
  session and clear *syntax-driven* folds, but do not clear manual
  ranges; when `manual_folds` is false it clears all installed folds.
- **No language installed** (`syntax_language == None`): syntax folds
  are absent; manual folds (if any) stay installed.
- **First refresh after install/reseed:** the highlight path has
  just done its synchronous initial parse (#407), so
  `committed_tree()`/`committed_source()` exist: compile the `Folder`
  once (`LanguageRegistry::folder`, cached in `syntax_folder`; reset
  the cache whenever the language changes), compute over the
  **whole document** — folds are global state, not viewport state, so
  unlike highlights there is no ±margin window and no
  `covered_lines` bookkeeping — and install into the editor. A
  `LanguageRegistry::folder` failure for a grammar language (query
  compile error) degrades to no syntax folds (logged/ignored, never a
  frame error).
- **Install only from a current committed tree.** `IncrementalSession::commit`
  can commit a job whose `target_version` is already behind the live
  buffer (edits landed while the background reparse ran); the
  resulting `syntax_version` is then older than
  `buffer.version()`. Fold ranges computed from that tree are in the
  *old* version's byte coordinates, which the editor's remap already
  passed, so installing them would corrupt anchors. Rule:
  `refresh_syntax_folds` recomputes/reinstalls syntax ranges **only
  when `state.syntax_version == Some(buffer.version())`** and that
  version differs from `folds_version`. When the committed tree lags
  (`syntax_version` older or `None`), keep the previously installed,
  remapped ranges and leave the fold dirty; the highlight path's next
  edit/commit cycle eventually reaches the current version, and the
  frame that observes it installs then. During the edit-issued lag
  the previous ranges stay in current coordinates because the editor
  remaps them on every edit hunk (§3.2) — analogous to serving the
  shifted highlight cache (#411), but unlike highlights a stale
  committed tree is never installed over them.
- **Steady state / net-zero:** when `syntax_version ==
  Some(buffer.version())` and differs from `folds_version`,
  recompute from `committed_tree()` + `committed_source()` and
  install. The net-zero-edit path in `refresh_syntax_highlights`
  already sets `syntax_version = Some(version)` when text matches the
  committed source, so folds catch up there too. Scrolling never
  dirties folds.
- **Dirty tracking:** `folds_dirty = true` on language set, on
  reseed (`replace_bytes_impl` where it already sets
  `highlights_dirty`), and when `manual_folds` is cleared. The
  refresh condition depends on `folds_version` vs current committed
  version, not on a latch that could be dropped when a stale commit
  lands; `folds_dirty` is an optimization/clear marker only.
  `folds_dirty = false` after a successful install for the current
  version.
- **Parse failure:** on `SyntaxPoll::Failed` the highlight path drops
  the session; folds keep their last remapped ranges and
  `folds_version` stays at the old value, so the next frame's fresh
  initial parse yields a current committed tree and reinstalls.
- **Blood / grammar-without-tree — deferred, not in v1.** Blood is
  not installable as a syntax language through capi today:
  `supported_highlight_language` returns `None` for Blood (the builtin
  registry has no grammar) and `set_language_impl` rejects bare
  `"blood"` with `InvalidArgument` and clears `"x.blood"` to plain
  text (`syntax_language == None`), tests pin that. So a Blood buffer
  never reaches `refresh_syntax_folds` with a language installed;
  wiring `fold_ranges_best_effort(language, None, src)` /
  `lexical_folds` would first require redefining Blood's capi language
  handling (fallback highlighting/indent), a separate product decision
  outside #741. `lexical_folds` stays available in `kestrel-syntax` and
  programmatic `set_fold_ranges` still works on any buffer. The
  `lexical_folds` O(pairs × prefix) row-count fix is likewise deferred
  with it (not touched by these slices).
- **Clearing:** `clear_syntax_language` (language `none`/path with no
  grammar) clears syntax-driven folds and resets `folds_version`,
  `syntax_folder`, `folds_dirty` (manual ranges, if installed, are left
  alone). `set_language` to a grammar language resets
  `manual_folds = false`, clears the previous ranges (manual or
  syntax), resets the folder/version fields and marks folds dirty; the
  next frame installs the new language's folds. Manual highlights clear
  syntax-driven folds only (manual ranges untouched); reseed calls
  `Editor::clear_fold_ranges()` and resets all of `folds_version`,
  `syntax_folder`, `manual_folds`, `folds_dirty`. A plain-text buffer
  therefore has no folds and every `z…` command is a well-defined no-op
  at the editor (the effect still flows for shell logging/telemetry).
- **Same-frame mapping change:** installing folds can close folds (e.g.
  ideavimrc `foldlevel=0` applied before the first frame) and change
  the display-row mapping after `refresh_syntax_highlights` ran.
  `frame_impl` therefore recomputes the logical viewport range via the
  display map after `refresh_syntax_folds` and, if it differs from the
  range just highlighted, calls `refresh_syntax_highlights` again
  before `encode_frame` (it is a fast no-op when coverage already
  contains the new range). This guarantees the first folded frame
  highlights the lines it actually draws.

### 2.3 Fold sources in v1

| Source | v1 | Where |
|---|---|---|
| Syntax tree queries | yes | `LanguageRegistry::folder(lang)`, `Folder::fold_ranges` over committed tree, whole document, per language in `crates/syntax/queries/*/folds.scm` |
| Lexical bracket fallback (Blood) | no — deferred | Blood is not an installable syntax language in capi today (§2.2); `fold_ranges_best_effort` / `lexical_folds` stay available in `kestrel-syntax` for a future language install |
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
(c) the one no-grammar case we actually ship, Blood, is plain text
in capi today (not an installable syntax language, §2.2), so lexical
folds would be unreachable without a separate Blood-language change;
they are deferred. `foldmethod` as a user option is out of scope (§9).
Marker folds are likewise absent in v1 rather than approximated.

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

### 3.2 Every buffer mutation remaps anchors, per changed hunk

The editor remaps all fold data (installed ranges' keys/rows and
every `manual` key) through each applied **edit hunk**, so between
reparses the installed set is always in current coordinates.
`FoldState` is pure over byte anchors (no `Buffer`), so the pure API
is byte-span based: `remap_edit(replaced_bytes: Range<usize>,
new_byte_len: usize, line_delta: isize, line_of_byte: &dyn Fn(usize)
-> usize)`. The editor converts each char-offset hunk against
`Buffer` (`byte_to_char`/`char_to_byte`) to a byte span for the keys
that move, computes the hunk's line delta, and passes a closure
mapping post-edit byte coordinates to their line; `line_delta` shifts
rows of folds strictly after the hunk, while intersecting folds
recompute their rows (both endpoints) from the remapped keys via
`line_of_byte`. Remapping one hunk — a replacement of byte range
`[a, b)` by `n` bytes, delta `d = n - (b - a)` — maps each fold
endpoint independently with explicit affinity:

| Endpoint `p` | New position |
|---|---|
| `p < a` | `p` (unchanged) |
| `p > b` | `p + d` (shifted) |
| `p == a == b` (pure insertion at `p`) | **start** → `p + n` (typed text precedes the fold start and is excluded); **end** → `p + n` (typed text at fold end is included) |
| `p == a < b` | **start** → `a` (replacement joins the fold); **end** → `a` (edit starts at the fold end, outside it) |
| `a < p < b` | **start** → `a`; **end** → `a + n` |
| `p == b > a` | `p` → `a + n` |

Consequences, all intended: editing strictly inside a fold grows or
shrinks it to cover the replacement; a straddling fold keeps its start
and shifts its end; deleting a fold's whole span `[start,end)` yields
start = end = `a` (an empty key, dropped at the next reconcile §3.3);
typing at the exact header start leaves the fold start after the
inserted text (the fold is not swallowed), while typing at the fold
end is inside it. Rows of ranges after the hunk shift by the hunk's
line delta; ranges intersecting the hunk get rows recomputed from
their remapped keys through the caller's `line_of_byte` closure at
remap time (only intersecting folds pay this — bounded by nesting
depth plus neighbours; the editor closure wraps `Buffer::line_of_char`).

**Hunks, not one coarse replace span.** A transaction may carry many
disjoint `Edit`s (multi-cursor); `edit.rs::apply_edits` applies them
last-to-first, and `after_transaction` remaps fold keys in that same
reverse order (or applies the hunks as one simultaneous map). More
importantly, the Vim bridge's current `apply_vim_to_editor` replaces
a single minimal-prefix/suffix middle with one `Edit`
(`bridge.rs::apply_vim_to_editor`); when one feed makes two separated
changes, that middle contains untouched text *between* them, and
treating it as one replaced hunk would stretch every fold touching
any of that untouched middle (e.g. two cursor inserts 20 chars apart
would swallow a fold between them). The bridge therefore must emit
**hunk-level edits** — each contiguous changed span as its own `Edit`
in one undo `Transaction` (a hunk diff such as the workspace's
`imara-diff` or an equivalent; a new `Editor::apply_replace_hunks` /
`edit.rs` transaction builder keeps this one undo step). Fold remap,
edit-opens-fold (§3.4), and the Vim snapshot remap all operate on the
same hunk list. Test: a fold between two changes in one feed keeps its
identity/closed state.

**Hook points** (all inside `Editor`, one private
`fn after_transaction(&mut self, tx: &edit::Transaction)` so no path
can forget): `apply_edit` (after the closure returns the applied
transaction), `apply_replace_range` / `apply_replace_hunks`, and the
undo/redo step applier in `view.rs` (`apply_step`: each `step.edits`
transaction applied to the buffer in order; forward and inverse
transactions both go through the same helper). The Vim bridge mutates
the editor only through those `Editor` entry points, so it is covered
as long as it passes hunks (§4.2/§7). `reseed` does not remap — it
clears (§2.2), like it clears highlights and undo. Remapping is
skipped entirely when no ranges are installed, so the no-folds
keystroke path is byte-for-byte today's. When installed, the cost is
a binary search to the first affected key plus a suffix shift —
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

### 3.4 The cursor invariant (named deviation from Vim)

**Invariant: no selection head or anchor ever rests on a hidden
line.** Every state change that could hide the cursor's line
prevents it at the moment of change.

**This is a deliberate deviation and must be described as one.** Vim
and Neovim allow the cursor's logical line to remain inside a closed
fold: `zc` with the cursor on line 4 of fold 2–5 leaves `line('.')` at
4 while rendering the cursor at the fold header's first column (Vim
`fold-behavior`: "While the cursor is on folded lines, the cursor is
always displayed in the first column"); `M`/search/word motions can
likewise land on a hidden logical line. Our core instead snaps the
selection to the enclosing closed fold's **header line**, because
frame rows, carets and selection geometry only exist for visible
lines and the bridge/shell coordinate contract forbids a caret on a
line with no row. The observable on-screen caret position (header,
first column/line start) matches Vim's rendered position; the
difference is the shell's ruler/line number (Vim's shows the hidden
actual line; ours shows the header). Justification: simpler frame and
selection invariants, no invisible caret, no hidden-line mutations;
no flip-flop with shell click math.

- `Editor::apply_fold_action` / `set_fold_ranges` /
  `set_foldlevel` / re-enable: after applying, any selection
  endpoint on a now-hidden line moves to the enclosing closed
  fold's header line (char = that line's start; the Vim bridge's
  normal-mode clamp and the editor's `clamped()` put it onto a
  char). Selections re-merge through `SelectionSet::add`. `zc` from
  inside a fold therefore ends on the fold's header line here (Vim
  keeps the hidden logical line, displayed on the header).
- Conversely, **any edit that would change hidden text opens the
  fold first**: before applying any buffer mutation (forward or
  inverse), the editor inspects every edit hunk and records manual
  *open* overrides for every closed fold intersecting any hunk.
  Invisible edits must be impossible. This covers `Editor::handle`
  text commands, `apply_replace_range`, `apply_replace_hunks`
  (Vim bridge), `replace_next_match`/`replace_all_matches`, and
  undo/redo (`apply_step`'s forward and inverse transactions — an
  undo restoring/deleting text inside a fold opens it). Checking only
  "selections' replaced range" is not enough: replace-all has many
  matches between two cursors and the Vim bridge's hunk range is not
  a selection.
- External selection installs (`SetSelections`, the capi
  selection exports, `find_next/prev_match`, `set_selection_line_col`)
  landing on hidden lines snap to the header the same way. Add the
  fold snap in `Editor::clamped`, and also clamp `apply_edit`'s
  returned `outcome.selections` (that path assigns selections directly
  and bypasses `clamped` today) so every selection-install point in
  `Editor` is covered. `set_selection_line_col` additionally calls
  `reveal_line(line)` before installing (programmatic jump, class B by
  analogy, §4.6).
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
  `zv` is a no-op. Named deviation: search scans the whole buffer
  including hidden lines and opens the match's folds, whereas Vim's
  search starting inside a closed fold skips matches in that fold
  (Vim `fold-behavior`). Core search is shared with find-next/jump-to-
  error and the shipped `n`/`N` `zv` mappings; opening the match is
  the intended UX and is accepted.
- **Class C — logical compute, snap on landing.** Everything
  else: counted `gg`/`G` (count is a *logical* line number, as in
  Vim), `:{line}` / ex goto, paragraphs `{`/`}`, sentences,
  sections `[[` etc., word motions `w`/`W`/`b`/`B`/`e`/`E`/`ge`/
  `gE`, text-object-adjacent landings, `gj`/`gk` if they ever
  land. If the computed target line is hidden, the cursor rests
  on the enclosing fold's header line instead (first non-blank
  or column rules then apply on the header), and the fold stays
  closed — matching Vim's no-`foldopen=jump` visibility, with the
  §3.4 header-snap deviation for the cursor's logical line. Word
  motions need one refinement (§4.2) so a fold does not become a
  wall words cannot cross.

Two Vim `foldopen` members are deliberately not class B in v1,
both documented deviations: `hor` (horizontal motion on a closed
fold's header opens it in Vim when moving onto/past the fold
text — here `h`/`l` on a header just move on the header), and
`block` (visual-block extension opens folds — §4.5 chooses this
one *in*, implemented in the visual layer not the motion layer).
`insert` is not in Vim's default either; entering Insert on a
header edits the header text with the fold still closed (§3.4 only
opens folds whose hidden lines a hunk touches). Named deviation: Vim
never leaves the cursor line folded in Insert mode and opens the fold
when Insert starts on a folded line; here the header's text is already
visible and the cursor is on the header by the §3.4 invariant, so the
fold stays closed until an edit hunk touches a hidden line.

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

Word-motion fold crossing (class C refinement, probed on Neovim
0.12.6): Vim treats a sequence of folded lines as one empty line for
word motions, so a closed fold is not a wall and its hidden words do
not exist for `w`/`b`. Exact observable rule:

- A step from a visible line *above* a fold follows normal word
  classification and may land on the closed header's visible words
  (e.g. `w` from the previous line lands on the header's first word).
- A step whose **origin is a closed fold's header line** (equivalently
  a hidden line, unreachable by the §3.4 invariant) skips the fold:
  for forward `w`/`W` the scan origin becomes the first char of the
  first visible line after the fold (`end_row + 1`), then the normal
  step runs once from there — so `w`/`W` lands on that line's first
  word start and `e`/`E` on its first word end (Vim: "stops once").
  For backward `b`/`B` the scan starts from the last char of the last
  visible line *before* the fold (`enclosing.start_row - 1`, or the
  header itself if the origin was reached from below) and steps once;
  if the landing is hidden it snaps per §3.4. `ge`/`gE` use the same
  origin-on-header rule while stepping to previous word ends.
- A step from a visible line *below* a fold whose logical landing is
  hidden (e.g. `b` from the line after a fold) resumes from the last
  char of the last visible line before the fold / snaps to the header
  per §3.4 rather than resting hidden.

Implement as a small origin-adjust loop around the existing
single-step functions in `counted_word_motion` (not a rewrite of the
classifiers), repeated while an origin/landing stays hidden (adjacent
folds), without consuming extra count. `w`/`W` from a header landing
after the fold and `b`/`B` from below snapping to the header are the
test cases that pin the rule.

**`kestrel-vim::state`.** `VimState` gains a `FoldState`
snapshot + the class-B hooks:

- `do_z_fold` applies the action to the snapshot immediately
  (so later keys in the same feed step over the just-closed
  fold) and still pushes `VimEffect::Fold` (§5.3).
- **The snapshot is remapped through Vim-side text edits too.**
  `VimState` mutates `self.text` at many sites in `state.rs` (`drain`,
  `insert_str`, `replace_range`, `replace_text`, `apply_operator_in_place`, …),
  so without a remap hook its snapshot's keys/rows go stale mid-feed
  (`feed("ddj")` would step over the old fold rows) and the bridge
  would write stale manual keys back. Slice 5 must add one helper
  (`VimState::remap_fold_edit(range_chars, new_len)` using the same
  §3.2 anchor/affinity rule against the Vim text, converting byte
  keys via the Vim text) and call it from every Vim text mutation site
  (or funnel those sites through a text-edit helper). `bump_text_version`
  already marks each edit site; the remap hook belongs beside it.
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
  ranges). `adopt_fold_closed_state` intersects the incoming manual
  map with the editor's currently installed keys (dropping unmatched
  stale keys rather than accumulating them), applies the level/enabled
  state, then runs the §3.4 snap; any resulting cursor move reaches
  Vim on the next feed through the existing external-cursor adoption.
  `synced_fold_version` updates in both directions; the fold clone is
  O(F) and happens at most once per fold change, never per motion-only
  feed (the #410 fast path checks the version counter first).

  **Keys must match despite bridge diffing.** The bridge applies Vim
  text to the editor as hunk-level edits (§3.2), and the Vim snapshot
  remaps through the Vim-side edits (§ above). To guarantee the manual
  keys written back are in the same coordinates as the editor's
  installed ranges: slice 7's `apply_vim_to_editor`/`apply_replace_hunks`
  must apply the same hunk sequence to both fold states (or pass the
  Vim edit hunks to the editor's remap instead of re-deriving from the
  final text), with a property test that after any feed touching text
  and folds, the Vim snapshot's `manual` keys are a subset of the
  editor's installed keys and carry the same closed state. A coarse
  single-range replace diff is not acceptable for fold remap (§3.2).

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
function to change.

**Scrolling and scrolloff use visible-line arithmetic too.** Vim's
screen motions count visible screen lines; leaving `zt`/`zz`/`zb`
(`do_z_scroll`), `adjust_viewport_for_cursor` (scrolloff) and
`<C-e>`/`<C-y>` (`do_scroll_viewport`) on logical-line arithmetic
misfires when a fold sits between `viewport_top` and the cursor (e.g.
scrolloff thinking the cursor is off-screen while it is visible).
Give `screen_motion`, `do_z_scroll`, `adjust_viewport_for_cursor` and
`do_scroll_viewport` the same visible-step helpers; `viewport_top`
remains a *visible* logical line (hidden inputs normalized to their
header per §1.6/§5), and every distance/count is visible lines:
`zt`/`zz`/`zb` place the cursor line at the visible top/middle/bottom
(offsets count visible lines), `<C-d>`/`<C-u>` half-page visible
lines, scrolloff keeps `eff` visible lines of context. The *status
JSON* `viewport_top` the shell adopts for engine-driven scrolls is
converted by capi to a display row through the display map (§1.6).
Counts on class-A motions count visible steps (`3j` over two closed
folds lands three displayed lines down); counts on `gg`/`G`/`%` stay
logical targets. `<C-d>`/`<C-u>` half-page moves count visible lines
because they route through `Motion::Down`/`Up` (`do_page` uses
`page_lines` = visible logical lines per §1.6).

### 4.5 Visual mode and operators over folds

- Visual extension uses the same motion engine, so `Vj` steps
  visible lines and a charwise `v` selection's *char range*
  naturally spans hidden text once the cursor passes the fold —
  operators then act on the full range, hidden lines included.
  That is Vim behaviour and needs no code beyond the motion
  classes.
- **Operator expansion over closed folds (all range kinds).** Vim
  `fold-behavior`: "When using an operator, a closed fold is included
  as a whole. Thus `dl` deletes the whole closed fold under the
  cursor." Probed on Neovim 0.12.6: with the cursor on a closed
  header, `dl`, `x`, `dw`, `D`, `cc`, `dd` and `yy` all operate on the
  entire fold (register = all fold lines), not header text only. So
  **every operator range — charwise or linewise, from motions, text
  objects, or visual selection — that intersects or starts on a closed
  fold expands to cover the whole fold and becomes linewise** over
  the fold's full logical line span. Implement at the one place
  operator ranges materialize (`range_for_motion`/`linewise_range`
  call sites in `operator.rs` and the visual operator path in
  `visual.rs`): after computing the range, grow it over every closed
  fold it touches (using the snapshot), converting to linewise when
  expansion occurs. `dd`/`yy`/`cc` on a header affect all fold lines;
  `dj` from the line above takes that line plus the entire fold.
  After a deleting operator, the fold's anchor collapses under §3.2
  remapping and drops at reconcile; the register holds the fold's real
  lines, and `p` pastes them back as ordinary lines (no fold is
  recreated — the reparse re-derives one if the syntax still forms
  one, in level-default state).
- Visual **block**: if a block selection's line span would
  include hidden lines, the folds covering them open first
  (`foldopen=block`, accepted from Vim's default set) — checked
  where `visual.rs` materializes block segments. v1 does not
  attempt column operations against still-hidden lines.
- Text objects (`ap`, `a{`, …) compute on logical text as today;
  operating with one whose range selects into a fold gets the same
  whole-fold expansion in the operator path above (and the editor's
  §3.4 edit-opens-fold still opens covering folds before applying the
  resulting text hunks, so no edit is invisible). The selection is not
  snapped (objects are ranges, not landings).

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
- **Counts per action (Vim `fold.txt`, probed on Neovim 0.12.6):**
  `zc`/`zo`/`za` use `count` (default 1); `zm`/`zr` subtract/add
  `count` from/to `foldlevel` (`v:count1`); `zC`/`zO`/`zA`/`zx`/`zX`/
  `zv`/`zM`/`zR` ignore count (the effect still carries whatever the
  user typed; `apply_action` ignores it for those actions).
- `zm`/`zr`: `foldlevel -=/+= count.unwrap_or(1)`, clamped to
  `0..=FOLD_LEVEL_ALL_OPEN`, then **clear `manual`**. This matches
  Neovim 0.12.6: a manual `zc`/`zo` does not survive a `zm`/`zr`/
  `:set foldlevel` step — the level is re-applied globally. `zM`:
  `foldlevel = 0`, clear manual. `zR`: `foldlevel =
  FOLD_LEVEL_ALL_OPEN` (99), clear manual. Deviation (named):
  Neovim's `zR` sets `'foldlevel'` to the buffer's highest actual
  fold level (e.g. 3) and `zr` clamps there; here `zR` stores 99 and
  `:set foldlevel?` echoes 99. Visibility is identical because levels
  are capped at 99 (§5.1, §11.11).
- `zx`: clear manual, then reveal cursor line. `zX`: clear
  manual only.
- `zc`: close the innermost *open* fold enclosing the cursor
  line (a fold on its header line counts as enclosing it for
  all `z` targeting), repeated `count` times outward (closing one
  fold per level until `count` are closed or none remain). `zo`:
  open the outermost *closed* enclosing fold, `count` times
  inward. `za`: inspect the innermost enclosing fold **once** — if
  it is closed, open `count` enclosing closed folds outward from
  it; if it is open, close `count` enclosing open folds outward
  from it (default 1; this is Vim's "that's not the same as
  repeating `za` count times"). `zC`/`zO`: close/open every
  enclosing fold **and every fold nested inside the outermost
  target**. `zA`: toggle the outermost enclosing fold and apply the
  same resulting state recursively to its nested folds. All write
  `manual` entries — including when the written state equals the
  level default (`zx` must be observable). Cursor on a line in no
  fold: no-op (Vim beeps; the effect still emits).
- `zv`: `reveal_line(cursor_line)` — manual-open every closed
  enclosing fold. A fold whose header line *is* the cursor line
  counts as enclosing it, so `zv` on a closed header opens it (Vim
  probe: `foldclosed(header) != -1`, and `zx`/`zv` on line 1 of a
  closed fold 1–9 opens it).
- **`foldenable` interaction (Vim parity, probed):** while
  `enabled == false`, `hidden_lines()` is empty regardless of stored
  state (Vim `nofoldenable` shows all folds open but retains manual/
  level state to restore on re-enable). Closing/normalizing actions
  **set `enabled = true`** in Vim: `Close`, `CloseRecursive`,
  `Toggle` when it results in closed, `ToggleRecursive` when it
  results in closed, `FoldMore`, `CloseAll`, `Update`, `Reset`.
  Opening actions (`Open`, `OpenRecursive`, `OpenAtCursor`,
  `FoldLess`, `OpenAll`) never change `enabled`. State writes always
  record even while disabled (for the opening actions), and
  re-enabling applies them. All actions are no-ops on visibility when
  no ranges are installed (the effect still emits; the state may
  record `foldlevel`/`enabled` changes).

### 5.2 Options plumbing

`VimOptions` gains `foldenable: bool = true` and
`foldlevel: i32 = 99` (`FOLD_LEVEL_ALL_OPEN`), parsed by `:set`
(`foldenable`/`nofoldenable`/`foldenable!`, `foldlevel=N`/
`foldlevel?`, plus abbreviations following the existing
`options.rs` patterns). `VimState`'s runtime fold state is its
`FoldState` snapshot; the two `VimOptions` fields mirror it for
`:set`/describe/status: `do_z_fold` updates the option values when an
action changes `foldlevel` or `enabled` (`zm`/`zr`/`zM`/`zR`/
`:set foldlevel`; closing actions re-enabling) so `:set foldlevel?`
and a later `:set` round-trip see the current numbers. `:set
foldlevel=N` clears manual (Vim re-applies the level) and sets the
snapshot/option together; `foldenable` toggles visibility without
clearing manual. In the bridge, fold state reaches the editor through
**one authoritative write-back** — `adopt_fold_closed_state(manual,
foldlevel, enabled)` (§4.2) — and `sync_display_options`-style option
push must be change-gated (compare against the last synced option
values) so it never overwrites a `zM`/`zr`/`zc` result on the next
feed with a stale `VimOptions.foldlevel`/`foldenable` or clears manual
via `Editor::set_foldlevel`. `Editor::set_fold_enabled` /
`set_foldlevel` remain the public Rust entry points (`set_foldlevel`
clears manual, matching `:set foldlevel`). Option changes made while a
`VimState` runs editor-less (pure `kestrel_vim_*` C path) apply to its
snapshot only; its folds still only emit effects (there is no frame
there to hide lines in — by design, that path is the standalone engine
the #827 tests pin).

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
  - *Wrapped:* **no O(visible-lines) prefix rebuild and no key on
    `buffer.version()`.** (`WrapMap` is already a cumulative-row
    index: `row_range_for_line(line).start` is the wrap row offset,
    O(1); `row_count()` is the total.) For a hidden logical line range
    `[s, e)`, its hidden wrap-row count is
    `wrap_row_start(e) - wrap_row_start(s)` (where
    `wrap_row_start(line_count) = row_count()`), O(1) per hidden
    range. The display cache keeps, per hidden range in
    `hidden_lines()`, that row count plus its prefix sum — O(#hidden
    ranges) work, built only when wrap is on and `hidden_lines()` is
    non-empty. Mapping a visible logical line `L` is
    `wrap_row_start(L) - hidden_rows_before(L)`; inverse mapping and
    total `display_row_count = wrap.row_count() - total_hidden_rows`
    use the same binary searches, O(log L + log F). Invalidation key:
    `(FoldState::version, wrap_generation)` where `wrap_generation`
    is bumped only when the wrap configuration/map is rebuilt or
    resized (`ensure_wrap_map` rebuild, `set_font_size` drop,
    `set_wrap_enabled` change, reseed) — **not** on ordinary
    `resync_wrap` edits. This is sound because the §3.4 invariant
    guarantees no edit ever touches a hidden line (an edit intersecting
    one opens its fold first, bumping `FoldState::version`): hidden
    lines' text and wrap row counts are unchanged by visible-line
    edits, and `WrapMap::apply_edit` shifts later lines' stored
    `first_row` offsets so `wrap_row_start` stays current. With no
    hidden lines the frame takes today's `WrapMap` path verbatim.
    A per-keystroke prefix rebuild over visible lines would be
    O(document) in wrapped+folded mode and blow the
    `editor/frame_keystroke_wrapped_60line_100k` budget; this scheme
    keeps every frame (edit or scroll) O(viewport + log F).
- `visible_rows` keeps both existing fast paths when
  `hidden_lines()` is empty (wrapped: today's segment walk;
  unwrapped: today's #327 streaming pass). With hidden lines,
  the unwrapped path streams logical lines in the gaps between
  hidden ranges intersecting the viewport (one
  `for_each_line_in_range` per gap), so shaping stays
  O(viewport). The wrapped path resolves the first visible line and
  offset once, then walks visible lines/segments from `WrapMap`
  skipping hidden ranges, emitting at most `viewport.row_count` rows.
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

## §7 Implementation slices

The design is accepted; slices run in this dependency order. Each slice
is a separate PR stacked on the previous one (rebase before merge),
stays within `CONTRIBUTING.md`'s ~500-line guideline where practical (if
a slice exceeds it, split before coding, do not grow the slice), and
touches only the named files/crates. **Any two slices sharing a file
(`view.rs`, `state.rs`, `capi/src/editor.rs`) must run serially, never
in parallel** — this order already serializes them. Every slice passes
`cargo fmt --all --check`, `cargo clippy -p <touched crates>
--all-targets -- -D warnings`, and its listed tests; the C ABI slice
runs the full workspace gate under the shared gate lock. The no-fold
equivalence rule is a gate on every slice: with no closed folds, frames
and motions must be bit-identical/behaviour-identical to `main`.

1. **Slice 1 — pure fold model in `kestrel-editor`.**
   Files: new `crates/editor/src/fold.rs`, `crates/editor/src/lib.rs`,
   `crates/vim/src/state.rs` (remove enum definition + one-line `pub use
   kestrel_editor::FoldAction;`), existing `crates/vim/tests/
   fold_effects.rs` unchanged in behaviour.
   Add `FoldKey`, `InstalledFold`, `FoldState`,
   `FOLD_LEVEL_ALL_OPEN`, normalization/laminarize/level/reconcile,
   pure `apply_action` (counts/enable rules of §5.1), `remap_edit`
   (affinity table §3.2), `hidden_lines` cache, `reveal_line`,
   `adopt_fold_closed_state`. No `Editor` integration yet.
   Tests: unit + proptests for laminar/sorted levels, disjoint hidden
   ranges, every `FoldAction` with/without counts and disabled state
   (including foldenable re-enable rules), edit remapping and exact-key
   reconciliation, nested/deleted/insert-at-start/insert-at-end
   boundaries. Gate: `cargo test -p kestrel-editor` and
   `cargo test -p kestrel-vim --test fold_effects`; clippy both crates;
   no behaviour change.
2. **Slice 2 — Editor ownership, lifecycle, cursor invariant.**
   Files: `crates/editor/src/view.rs`, `crates/editor/src/frame.rs`
   (`clamped`).
   Add `Editor` fold fields/methods from §1.4 (except frame/display-row
   APIs, slice 3), `after_transaction` remap hook called from
   `apply_edit`, `apply_replace_range`, `apply_replace_hunks` (added
   here as a multi-`Edit` Transaction entry point) and `apply_step`
   (undo/redo); edit-opens-fold inspects every edit hunk before applying
   (for handle commands, replace-next/all, bridge hunks, undo/redo);
   selection snap in `clamped` and after `apply_edit` outcome
   selections; `reseed` clear; `set_fold_enabled`/`set_foldlevel`;
   `adopt_fold_closed_state` (intersect manual with installed keys +
   §3.4 snap). Tests: remap through `handle` + undo/redo + multi-hunk
   tx; hidden-edit opens fold (including replace-all and undo);
   external selection snap; reseed clears; disabled hides nothing;
   no-fold fast path unchanged. Gate: `cargo test -p kestrel-editor`
   (including robustness proptests); clippy; no frame API changes yet.
3. **Slice 3 — display map, hidden-row frame, placeholder, `FrameInfo`.**
   Files: new `crates/editor/src/display.rs`, `crates/editor/src/
   view.rs` (`wrap_generation` only), `crates/editor/src/frame.rs`,
   `crates/editor/src/lib.rs`, `crates/bench` fold benches/budgets.
   Display map (unwrapped arithmetic; wrapped O(1)-per-hidden-range
   wrap-row totals + prefix cache keyed on `(FoldState.version,
   wrap_generation)` per §6 — **not** keyed on `buffer.version()`, no
   O(visible lines) per-edit rebuild), bump `wrap_generation` only on
   wrap config/map rebuild/resize/font/reseed; `viewport_logical_lines`
   helper (§1.6); `visible_rows` skips hidden lines; `VisibleRow`/
   `FoldRowInfo`; placeholder background rect + ASCII suffix;
   `FrameTheme` fields `fold_background`/`fold_placeholder`;
   relative numbers in visible logical-line space (§1.3); selection
   rect extension over closed headers; `FrameInfo`/`last_frame_info`/
   display-row query APIs (taking `width_points`); `encode_frame`
   records `FrameInfo`. Update `frame.rs` unit expectations only where
   a new non-fold behavior is not expected (none should differ).
   Tests: unwrapped/wrapped fold frame primitives, placeholder/suffix
   and clipping, relative-number spacing with folds and with wrap,
   selection covers hidden span, caret never on hidden line, frame info
   row mapping and pre-frame shape, cache invalidation on fold
   toggle/install/re-wrap/reseed, **not** invalidated per keystroke,
   no-fold frame equals `main` baseline; proptest arbitrary fold ranges
   + viewport never emits hidden rows. Benches: run existing budgets in
   `crates/bench/budgets.toml` (`editor/frame_keystroke_60line_100k`,
   `editor/frame_keystroke_wrapped_60line_100k`,
   `editor/frame_cold_60line_100k`,
   `editor/frame_long_lines_60row_38kib`) and add fold-closed
   frame/scroll/keystroke benches (unwrapped, wrapped, and wrapped+folded
   keystroke with many folds) with budgets (see §8). Gate: editor tests
   + `cargo test -p kestrel-bench --benches` smoke + criterion numbers
   in PR; no `KDL1` wire change.
4. **Slice 4 — Editor movement and find over hidden lines.**
   Files: `crates/editor/src/movement.rs`, `crates/editor/src/view.rs`,
   `crates/editor/src/find.rs` (only if needed; find stays pure).
   Add `apply_motion_folded` / visible stepping for `Up`/`Down` and
   class C snapping; route `apply_move` only when `hidden_lines`
   non-empty; reveal on editor find-next/prev/replace-next landings
   (find-all / count stay non-moving); `set_selection_line_col` reveal
   in capi is slice 9. Tests: stepping over/into folds, goal column,
   no-fold proptest equals `apply_motion`, find reveal. Gate: editor
   tests + movement proptests + existing movement bench budget; clippy.
5. **Slice 5 — Vim options, fold snapshot (with edit remap), actions,
   count.**
   Files: `crates/vim/src/options.rs`, `crates/vim/src/state.rs`,
   `crates/capi/src/vim.rs` (effect encoding).
   Parse/query/describe `foldenable` and `foldlevel`; `VimState` gains
   fold snapshot + `set_fold_state`/accessors and the
   `remap_fold_edit(range_chars, new_len)` helper called at **every**
   Vim text mutation site in `state.rs` (§4.2); `do_z_fold` applies
   `FoldAction` to the snapshot immediately and pushes
   `VimEffect::Fold { action, line, count }` taking `self.count.take()`;
   JSON adds `"count"`.
   Tests: options parse/query/E518 unaffected; each `z…` action with
   counts changes snapshot state and emits count; disabled/enable rules;
   Vim snapshot remap through insert/delete/operator edits and multi-edit
   feed; `fold_effects.rs` updated. Gate: `cargo test -p kestrel-vim` +
   capi vim tests; clippy.
6. **Slice 6 — Vim fold-aware motions, operators, visual.**
   Files: `crates/vim/src/motion.rs`, `crates/vim/src/state.rs`,
   `crates/vim/src/operator.rs`, `crates/vim/src/visual.rs`.
   `MotionContext.hidden_lines`; visible `move_down`/`move_up`
   replacement helpers; `screen_motion` visible walking; `do_z_scroll`,
   `do_scroll_viewport`, `adjust_viewport_for_cursor` visible-line
   arithmetic (§4.4); class A/C dispatch and class B
   `opens_folds_on_land`/reveal hooks in `complete_motion`, search
   accept, `do_search_repeat`, undo/redo cursor restore; word-motion
   fold crossing from closed headers (§4.2); **all** operator ranges
   expanding over touched closed folds to linewise (§4.5); visual block
   opens covering folds; cursor clamp snap; `set_viewport_top` hidden
   normalization.
   Tests: class A/B/C motion table, `3j` across folds, `H/M/L` counts,
   `gg`/`G`, word motions from header/above/below folds, search/`n`/`N`/
   `zv` shipped mappings, `%`/marks/undo reveal, `dd`/`dj`/`yy`/`cc`/
   `x`/`dl`/`dw`/`D` over closed folds (whole fold), `Vj`, block
   visual, scrolloff/`zt`/`zz`/`zb`/`C-e`/`C-y` with folds, empty
   `hidden_lines` equals existing tests. Gate: vim tests + bridge
   proptest + capi vim sequence proptest/clippy.
7. **Slice 7 — Bridge fold sync + hunk-level editor edits.**
   Files: `crates/vim/src/bridge.rs`, `crates/editor/src/edit.rs`,
   `crates/editor/src/view.rs` (hunk replace entry point if not already
   added in slice 2).
   Two-way fold snapshot sync including `VimState::new` slow path and
   fold-only fast path; option/foldstate write-back on both
   `apply_to_editor` paths; **hunk-level diff** for applying Vim text
   to the editor (`imara-diff` or equivalent; replaces the single
   prefix/suffix middle range), passing the same hunks to fold remap
   and edit-opens-fold so folds between separated changes survive;
   `adopt_fold_closed_state` key matching invariant (§4.2).
   Tests: editor+Vim end-to-end `feed("zc")` hides rows and `zo`
   restores; separated edits + fold in one feed preserve the fold's
   identity/closed state; snapshot/editor manual keys agree after
   feeds with edits+folds; `sync_from_editor`/`apply_to_editor` round
   trip incl. external edit reseed; fold-only fast path. Gate:
   `cargo test -p kestrel-vim` + editor/capi tests + clippy.
8. **Slice 8 — capi syntax fold refresh lifecycle.**
   Files: `crates/capi/src/editor.rs`.
   `EditorState` fold fields (`manual_folds`, `syntax_folder`,
   `folds_dirty`, `folds_version`),
   `refresh_syntax_folds` after `refresh_syntax_highlights` in
   `frame_impl`; install only when `syntax_version == Some(buffer.version())`
   (§2.2); `frame_impl` passes the display-map logical viewport range
   to `refresh_syntax_highlights` and re-runs it if fold install
   changed the mapping (§1.6/§2.2); Vim viewport sync after encode from
   `FrameInfo` with visible-logical-line `page_lines` (§1.6); lifecycle
   on set/clear language, manual highlights, reseed. Blood/lexical
   folds are out of v1 (§2.2).
   Tests: first frame with `foldlevel=0` highlights the visible folded
   lines; scroll with folds closed highlights correct logical lines;
   refresh after initial parse, background commit, **stale commit
   (target version behind buffer) keeps remapped ranges**, net-zero
   edit, parse failure; language switch/clear, manual highlight
   interaction, manual ranges precedence; `page_lines`/`H`/`M`/`L`
   after folded frame; `cargo test -p kestrel-vim` + capi
   editor/highlight tests; benches `syntax/fold/ranges_1k_lines` and
   existing frame budgets. Gate: these crates green + bench smoke; no
   flags/wire change.
9. **Slice 9 — C ABI surface, header, contract docs.**
   Files: `crates/capi/src/editor.rs`, generated
   `crates/capi/include/kestrel.h`, `ARCHITECTURE.md`, `README.md`
   (docs link already added by this design PR).
   Add `kestrel_editor_frame_info`,
   `kestrel_editor_display_row_count`,
   `kestrel_editor_logical_line_for_display_row`,
   `kestrel_editor_display_row_for_logical_line` (all with
   `width_points`), `kestrel_editor_fold_action`,
   `kestrel_editor_set_fold_ranges` (count 0 clears/returns to syntax)
   with rustdoc; `set_selection_line_col` reveals line (§4.6);
   regenerate header via cbindgen 0.28 per `.github/workflows/ci.yml`;
   document the shell contract/versioning in `ARCHITECTURE.md`.
   Tests: `header_hygiene`, C ABI tests for every new export
   (null/error/status, OutOfRange, JSON shape pre/post frame, mapping
   round trips unwrapped/wrapped, manual ranges vs syntax refresh,
   `fold_action` spellings + counts, existing `frame`/
   `vim_fold_effect_through_editor_c_abi` unchanged), full workspace
   gate (`cargo fmt --all --check`, clippy workspace, `cargo test
   --workspace`, bench smoke) under `/tmp/kestrel-core-gate.lock`. Gate:
   all green; old frame blob byte-identical in no-fold fixture cases.

**Slice S — shell adoption (out of scope for `kestrel-core`; named here).**
The Swift shell reads `frame_info` after each frame: uses
`total_display_rows` for scrollbar extent, `anchored_first_row` to
adopt a stable viewport after a fold change, and
`logical_line_for_display_row`/`display_row_for_logical_line` (passing
the same `width_points` as the frame) for click/gutter/scroll mapping
instead of its own `y → first_row + row` math; it must not attempt to
hide lines or fold itself. The old shell pin remains functional without
this: it draws the header + suffix blob; while a fold is closed its
scrollbar extent, click mapping, and (after fold changes above the
viewport) scroll position are approximate. Named here so core's
additive contract has an owner; not part of the #741 core
implementation PRs.

## §8 Test plan and benchmarks

### Test matrix

- **Pure model (slice 1):** `FoldState::install` arbitrary ranges
  (including crossing/duplicate/out-of-range/one-line) always yields
  sorted, laminar, level-labelled folds, disjoint hidden ranges, and
  no panic; every `FoldAction` with/without counts and disabled state
  (closing/update actions re-enable `foldenable`; opening actions do
  not); `2za` opens/closes two folds (decision made once); exact-key
  reconciliation keeps/drops manual entries as specified; `remap_edit`
  matches an independent byte-offset model for insert at start/end,
  delete, replace at boundaries, inside folds, and across folds;
  `reveal_line`/enclosing lookups on nested folds (including header
  line as enclosing).
- **Editor invariants (slice 2):** no selection endpoint on a hidden
  line after every entry point (`handle`, `apply_replace_range`,
  `apply_replace_hunks`, undo/redo, `SetSelections`, `clamped`
  outcome, fold action, install, foldlevel, re-enable, reseed); editing
  hidden text opens covering folds before the edit for every hunk
  (including replace-all and undo/redo); key remap through
  `Editor::handle` and undo/redo and a multi-hunk transaction; hunk
  between two separated changes survives unchanged; reseed clears
  ranges/overrides/state; no-fold command paths are byte-identical.
- **Frame (slice 3):** unwrapped and wrapped frames with closed nested
  folds, a fold at viewport start/end, fold spanning viewport, header
  at parse boundary, long header clipping suffix, CRLF/Unicode lines,
  multi-cursor carets and selections over folds, relative/absolute
  gutter numbers (visible logical-line spacing; wrap segments do not
  add), resize/re-wrap/font change invalidation, no hidden row
  shaped/painted; `FrameInfo` row mapping, pre-frame JSON shape, and
  `anchored_first_row` across toggles; display-row queries take width
  and round-trip wrapped rows; no-fold frame bytes unchanged vs
  baseline; proptest frame never emits hidden logical lines and never
  allocates O(F). Cache test: a keystroke edit between frames does not
  rebuild an O(visible-lines) wrapped cache (instrument/time it).
- **Motions (slices 4/6):** class A/B/C table; empty `hidden_lines`
  proptest equals existing motion results; `j`/`k`/`3j` across folds;
  `H`/`M`/`L` with counts; `gg`/`G`/counts; `w`/`W`/`e`/`E` from above
  a fold landing on the header, then from the header skipping to the
  first word after the fold, and `b`/`B` from below snapping to the
  header; `f`/`t` and `%`; marks and `''`/`` `` ``; `/`/`?`/`n`/`N`/
  `*`/`#`/`g*`/`g#` including shipped ideavimrc `zv` mappings; `C-d`/
  `C-u`, `zt`/`zz`/`zb`, `C-e`/`C-y`, and scrolloff in visible-line
  units; `dd`/`dj`/`yy`/`cc`/`x`/`dl`/`dw`/`D`/`p` around folds (all
  operators expand a touched closed fold to whole lines, §4.5); visual
  char/line/block; text objects touching folds; insert/escape on
  header; undo/redo restoring cursor into a fold; cursor-snap tests
  document the named §3.4 deviation.
- **Bridge / snapshot (slice 7):** `feed("zc")` hides rows and `zo`
  restores; fold-only fast path; `VimState::new` slow path clone;
  separated edits + a fold in one feed preserve fold identity/closed
  state; property test snapshot manual keys ⊆ editor installed keys
  with equal closed state after edits+folds; external edit reseed.
- **Lifecycle / C ABI (slices 8/9):** first frame with
  `foldlevel=0` highlights the lines it draws; scrolling with folds
  closed highlights correct logical lines; initial sync parse → folds
  installed on first frame; background reparse commit updates ranges
  while preserving closed keys; **stale commit (target version behind
  buffer) never installs old-coordinate ranges**; parse failure keeps
  shifted ranges and retries; net-zero edit fast path; language
  switch/clear, manual highlight install, manual fold ranges (count 0
  resets), reseed, `replace_bytes`; Blood/plain-text buffers have no
  folds; `page_lines` counts distinct
  visible logical lines (hidden gaps don't inflate it); `kestrel_frame`
  old shell shape untouched; new exports' JSON/string ownership,
  null/NaN/invalid arguments, width handling, out-of-range rows →
  `OutOfRange`, invalid `fold_action` spelling → `InvalidArgument`;
  cbindgen header hygiene C compile; no-fold `kestrel_frame` fixture
  byte-identical.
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
budget and are included in slice 3/4/8 PRs:
`editor/frame_keystroke_60line_100k`,
`editor/frame_keystroke_wrapped_60line_100k`,
`editor/frame_cold_60line_100k`, `editor/frame_long_lines_60row_38kib`,
`syntax/fold/ranges_1k_lines`. Add criterion benches and budgets for:
closed-fold frame (unwrapped and wrapped) on the 100k-line fixture,
**wrapped+folded keystroke on 100k lines with many closed folds** (the
regression guard for the §6 cache-key rule — must stay in the same
class as the existing wrapped keystroke budget), fold toggle + edit
remap on 100k lines with many folds, and a fold-closed motion/scroll
sweep. Budgets are set from measured
developer means with the repo's usual generous CI headroom (see
`crates/bench/README.md`); the PR must report before/after numbers.
Gate rule: per-frame work with folds closed stays O(viewport + log F),
no per-frame O(F)/O(document) scan and no per-edit O(visible-lines)
rebuild; per-commit fold query/install costs are reported separately
from frame budgets.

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
  display/logical row mapping exports (taking the frame's
  `width_points`) let the shell convert its `first_row`, scrollbar
  extent, clicks, and scroll anchoring. The shell's old `first_row`
  scroll offset remains accepted; with no closed folds every
  value/meaning matches today. After a fold change, the shell reads
  `anchored_first_row` to keep the same logical line under the top of
  the viewport (the old pin still draws a valid blob, but its view
  position can jump when a fold changes above the viewport, and its
  scrollbar/click mapping is approximate while a fold is closed).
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
  a valid blob; scrollbar/click mapping and post-fold view position are
  approximate only while folds are closed), then shell slice S consumes
  `FrameInfo`.

## §11 Review resolutions (were open questions)

Resolved by the Flash reviewer/master on 2026-12-17 after reading the
code and probing Neovim 0.12.6 where Vim semantics were in question:

1. **`zm`/`zr` and manual overrides — RESOLVED: clear (matches
   Neovim).** Probed: a manual `zc`/`zo` does not survive `zm`/`zr` or
   `:set foldlevel`; the level is re-applied globally. Keep the clear
   rule.
2. **Default foldlevel/foldenable — RESOLVED: `foldenable=true`,
   `foldlevel=99`.** Deliberate, named product deviation from stock
   Vim's `foldlevel=0`; preserves today's frames and the old shell pin.
3. **`Viewport::first_row` semantic unification — RESOLVED: adopt
   unified display-row space.** Shell slice S must adopt
   `FrameInfo`/`anchored_first_row` and pass `width_points` to mapping
   queries; the old pin still draws valid blobs but may jump when a
   fold changes above the viewport.
4. **Placeholder visual/content — RESOLVED: keep** ASCII
   `  ... N line(s)`, `fold_background` defaulting to `current_line`,
   `fold_placeholder` to `gutter_foreground`, no chevron, suffix on
   last wrapped segment, clipped at viewport edge.
5. **`FrameInfo` shape — RESOLVED: keep viewport-sized rows + row
   mapping exports.** `fold` info is repeated on every produced display
   row of a closed header line; mapping exports take `width_points`.
   Pre-frame JSON is all-zero/null/empty as specified in §1.4.
6. **Exact-anchor reconciliation — RESOLVED: keep exact `FoldKey`**,
   remapped per **edit hunk** (not per coarse diff). No fuzzy matching.
7. **Edit-opens-fold and selection rects — RESOLVED: keep, broadened
   to every edit hunk and undo/redo**, not just selections; selection
   rect extension over closed headers kept.
8. **Word-motion fold crossing — RESOLVED: fixed per Neovim probe.**
   Forward word motions from a closed header skip to the first word
   after the fold; backward skip/snap before the fold; a step from
   above may land on header words (§4.2). The earlier "only when the
   landing is hidden" wording was wrong and is replaced.
9. **Programmatic C ABI surface — RESOLVED: keep additive**
   `kestrel_editor_fold_action` / `kestrel_editor_set_fold_ranges`.
10. **Fold `count` in effect JSON — RESOLVED: additive `"count"`
    key accepted** (`null` when absent; action strings unchanged).
    Shell slice S should exercise tolerating the extra key; this is not
    a wire-protocol change (`KDL1` and local C ABI only).
11. **`foldlevel` cap/arithmetic — RESOLVED: cap at 99; `zR` stores
    99** (named deviation from Neovim's highest-actual-level echo;
    visibility identical). No `foldlevelstart` in v1.
12. **Blood lexical folds — RESOLVED: deferred, not in v1.** Blood is
    not an installable syntax language in capi today
    (`supported_highlight_language` returns `None` for Blood;
    `set_language` rejects `"blood"` and clears `"x.blood"` to plain
    text, pinned by existing tests), so the fallback had no trigger.
    `kestrel-syntax`'s `fold_ranges_best_effort`/`lexical_folds` stay
    available and `set_fold_ranges` works on any buffer; wiring Blood
    folds needs a separate Blood-language decision (including the
    `lexical_folds` O(n²) row-count fix) in a follow-up.
13. **Persistence — RESOLVED: in-memory only** per Editor; reseed/reopen
    clears; options still come from ideavimrc each session.
14. **Slice breakdown — RESOLVED: 9 core slices** (bridge sync split
    from capi lifecycle; see §7), `FoldAction` moved to
    `kestrel-editor` and re-exported from `kestrel_vim::state`; any
    slice exceeding the ~500-line guideline splits before coding.
15. **Performance budgets — RESOLVED: set from measured slice
    baselines**, with an added wrapped+folded keystroke budget guarding
    the §6 cache key (no per-edit O(visible-lines) rebuild).

## §12 Review findings folded into this revision (2026-12-17)

Strict contract review against `origin/main` found the following
material flaws in the original draft; each is fixed above:

1. **`frame_impl` highlight range.** It passed display `first_row` as
   logical lines to `refresh_syntax_highlights`; with folds closed it
   would highlight the wrong region. Fixed in §1.6/§2.2/§8 (display-map
   `viewport_logical_lines`, same-frame re-highlight after fold
   install).
2. **Stale committed tree install.** `poll_syntax_job` can commit a
   tree whose `target_version` lags the buffer; installing folds from
   it would use old byte coordinates. Fixed in §2.2 (install only when
   `syntax_version == Some(buffer.version())`).
3. **Coarse bridge diff vs fold anchors.** `apply_vim_to_editor`'s
   single prefix/suffix replacement spans untouched middle text between
   separated changes; remapping folds through it swallows folds between
   edits. Fixed in §3.2/§4.2/§7 slice 7 (hunk-level edits; same hunks
   for editor and Vim snapshot; key-match invariant).
4. **Vim snapshot not remapped on Vim edits.** `VimState` mutates
   `self.text` at many sites with no fold remap; mid-feed motions and
   bridge write-back would use stale keys/rows. Fixed in §4.2/§7
   slice 5 (`remap_fold_edit` at every mutation site).
5. **Wrapped performance cache keyed on buffer version.** Rebuilding an
   O(visible-lines) prefix per edit in wrapped+folded mode is
   O(document) per keystroke and breaks the frame budget. Fixed in §6
   (O(1)-per-hidden-range WrapMap row offsets; invalidate on fold/wrap
   config only; added wrapped+folded keystroke bench).
6. **Cursor invariant claimed Vim parity.** Vim/Neovim leave the
   cursor's logical line inside a closed fold and display it at the
   header first column; this design deliberately snaps to the header.
   Fixed in §3.4 (named deviation + justification; test/doco wording).
7. **Operators on closed folds.** Original said charwise ops on a
   header act on header text only; Vim/Neovim expand **all** operators
   touching a closed fold to the whole fold as lines (probed `dl`, `x`,
   `dw`, `D`, `cc`, `dd`, `yy`). Fixed in §4.5/§8.
8. **Word-motion crossing rule.** Original triggered only on a hidden
   landing, so `w` from a header would stay in header text; Neovim
   probes show a closed fold is treated as an empty line, with forward
   steps from the header skipping to the first word after the fold and
   backward steps skipping/snapping before it. Fixed in §4.2/§8.
9. **Relative numbers.** Original said display rows; Neovim probes show
   relative numbers count folded visible **logical** lines and ignore
   wrap continuation rows. Fixed in §1.3/§8.
10. **Display-row query signatures lacked width.** Wrapped mapping
    cannot be computed without width; added `width_points` to Rust and C
    query exports and defined pre-frame JSON/errors in §1.4.
11. **`set_page_lines` formula.** `last - first` over logical lines
    overcounts hidden lines and undercounts wrapped lines; fixed to
    count distinct visible logical lines in the frame (§1.6/§8).
12. **Edit-opens-fold coverage.** Original checked only selection
    replaced ranges; replace-all, bridge edits, and undo/redo inverse
    transactions can touch hidden text without a selection there; and
    `apply_edit` outcome selections bypassed `clamped`. Fixed in §3.4
    (all edit hunks + outcome clamp).
13. **`foldenable` semantics.** Vim closing/update actions set
    `foldenable`; original made every action a visibility no-op while
    disabled. Fixed in §5.1 (probed Neovim: `zc/zm/zM/zx/zX` re-enable;
    `zo/zr/zR` do not) and clarified count per action/`za` rule.
14. **Scrolling/scrolloff arithmetic.** Original kept `zt`/`zz`/`zb`,
    scrolloff, `C-e`/`C-y` on logical-line arithmetic; fixed to
    visible-line units in §4.4/§6 slices.
15. **Slice ownership/collisions.** Split old slice 7 into bridge sync
    (slice 7) and capi lifecycle (slice 8); named every owned file
    including `state.rs` in slice 1/5 and `edit.rs`/`view.rs` in
    slice 7; serial rule for shared files (§7).
16. **Old-shell-pin claim.** `Viewport::first_row` reinterpretation can
    move the view when a fold changes above the viewport, not just
    scrollbar/click drift; wording corrected in §1.1/§1.6/§10.
17. **Frame contract / additive ABI confirmation.** No `KDL1` wire
    change, no existing C signature changed, `FrameInfo`/new exports
    additive only; `VimEffect::Fold` gains `count` (workspace enum,
    JSON additive). This remains a pass.
18. **Blood lexical folds unreachable.** The draft routed Blood to
    `fold_ranges_best_effort` in `refresh_syntax_folds`, but capi's
    `supported_highlight_language` returns `None` for Blood and
    `set_language_impl` rejects `"blood"` / clears `"x.blood"` to
    `syntax_language = None` (tests pin this), so `syntax_language`
    is never `Some(Blood)`. Deferred out of v1 in §2.2/§2.3/§7
    slice 8/§11.12; no unreachable branch or syntax-crate change in
    the slices.
19. **Option vs snapshot authority.** §5.2 now makes `do_z_fold`
    update `VimOptions.foldlevel`/`foldenable` mirrors and gates the
    bridge's option push so a stale option cannot overwrite a
    `zM`/`zr`/`zc` result or clear manual via `set_foldlevel`.
