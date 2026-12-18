# Kestrel Vim conformance corpus

A data-driven corpus of Vim behaviour cases for `kestrel-vim`, derived from
Will's IdeaVim/LazyVim config (`mapleader = " "`, `ignorecase`+`smartcase`,
`jj` escape, expr `j`/`k` and LazyVim `n`/`N` mappings, `<>` visual reselect,
and the bundled `commentary` / `surround` / `mini-ai` / `argtextobj`
extensions). Each case is:

```
initial buffer + cursor + mode + key sequence  →  expected buffer + cursor + mode (+ registers)
```

Expectations encode Vim/plugin **behaviour** from the Vim documentation and
the config's documented semantics. No Vim, IdeaVim, or plugin source was
copied (see `LICENSING.md`); cases marked `verify:` in their `notes` field
encode the documented rule as we understand it and should be re-checked
against a reference editor when the owning issue is implemented.

## Layout

| File | What |
|---|---|
| `corpus.json` | 599 cases (generated; checked in) |
| `tools/gen_corpus.py` | The generator. Regenerate with `python3 tools/gen_corpus.py` |
| `src/lib.rs` | Case schema, corpus loading, cursor/mode helpers |
| `tests/replay.rs` | Schema checks, live replay, `#[ignore]`d per-issue groups |

Run it with:

```sh
cargo test -p kestrel-vim-corpus
```

## Case schema

All offsets are **char offsets** (Unicode scalar counts), matching
`kestrel-buffer`. `*_lc` restates the same position as `[line, char-column]`
for review and is cross-checked by the schema test.

| Field | Meaning |
|---|---|
| `id`, `category` | Stable id (`op-dw-001`) and category (below) |
| `needs` | Issue that must land before live replay: `21` keymap layer, `22` motions in `kestrel-vim`, `51` operators/text-objects/registers, `52` visual/search/ex, `98` plugin behaviours. `null` = live today |
| `live_mode` | Derived: whether `kestrel_vim::transition` already reproduces the final mode (never hand-set; the generator recomputes it from the scaffold rules) |
| `buffer`, `cursor`, `cursor_lc`, `mode` | Initial state (always starts in Normal mode) |
| `sel_anchor` | Visual-mode fixed end, when relevant |
| `keys` | Tokens: single characters, or `<Esc>`, `<CR>`, `<Space>`, `<C-v>` |
| `expect_buffer`, `expect_cursor`, `expect_cursor_lc`, `expect_mode`, `expect_sel_anchor` | Expected state |
| `registers` | Expected registers (only listed ones asserted). `{"\"": null}` asserts the unnamed register is untouched (black hole). Linewise text ends with `"\n"` |
| `notes` | Assumption or disputed-semantics flag |

## Categories → owning issue

| Category | Cases | Needs |
|---|---|---|
| `motions` | core motions, counts, grapheme/empty-buffer edges | live subset via `kestrel-editor::movement`; `e`/`E`/`ge`/`f`/`F`/`t`/`T`/`;`/`,`/`%`/`{`/`}` live via `kestrel-vim::motion` (#22, landed in #87); `{n}\|` column cases live since #622 |
| `operators` | `d c y > < =`-family, `gu gU g~`, `x X r s ~ J`, linewise ops | #51 |
| `text-objects` | `iw aw i" a" i' a' i( a( i{ a{ i[ a[ ip ap is as` | #51 |
| `registers` | named/unnamed/`0`/`+`/black-hole/append, dot-repeat | #51 |
| `insert` | `i a I A o O` + typing, `<CR>` splits, `R` replace | #51 |
| `visual` | `v V <C-v>`, `o`, `gv`, visual objects, visual shift + reselect | #52 |
| `search` | `/ ? n N * #`, smartcase (incl. `\c`/`\C`), regex, `gn`, `:s///` | #52 |
| `config` | `jj` escape, `<Space>` Nop, `<leader>ur`, `<Esc>` | #21 |
| `surround` | `ys cs ds S` and `gsa gsd gsr` aliases | live (#98) |
| `commentary` | `gcc`, `gc{motion}`, visual `gc` | live (#98) |
| `mini-ai` | `iq aq ib ab` | live (#98) |
| `argtextobj` | `ia aa` | live (#98) |

#98 (surround/commentary/mini-ai/argtextobj on top of #51) has landed;
each category replays live in `tests/replay.rs`
(`surround_live`/`commentary_live`/`mini_ai_live`/`argtextobj_live`).
The corpus issue is #97.

## What replays live today

* **Mode transitions** (`live_mode`, 451 cases): keys are fed through
  `kestrel_vim::transition`; the final mode must match.
* **Basic motions** (`needs: null`, 193 cases): `h l w b 0 ^ $ j k gj gk gg G`
  with counts, replayed against `kestrel-editor::movement` plus the
  Vim Normal-mode cursor clamp (cursor on a character; `h`/`l` never cross
  a line break; counted `j`/`k` clamp to existing lines). `gj`/`gk` equal
  `j`/`k` because the config sets `nowrap` (and its expr mapping uses real
  lines whenever a count is present).
* **Plugin behaviours** (#98, live): surround (`ys`/`cs`/`ds`/visual
  `S`/`gsa`/`gsd`/`gsr`), commentary (`gcc`/`gc{motion}`/visual `gc`
  over `commentstring = "// %s"`), mini.ai (`iq`/`aq` any-quote,
  `ib`/`ab` any-bracket), and argtextobj (`ia`/`aa`) cases replay
  against `VimState` (buffer/cursor/mode/registers).
* **Engine motions** (`needs: "22"`, all 67 cases): `e E ge gE W B f F t T ; , % { }`
  and punctuation-word variants, plus the three `{n}|` column cases,
  replayed against `kestrel-vim::motion` (`parse_motion`/`apply_motion`
  with a threaded `MotionContext`). (When #87 landed, this replay
  corrected nine hand-written expectations — paragraph motions land on
  the empty line, `%` from inside brackets jumps to the next bracket's
  match.)
* **Operators / text objects / registers / insert** (`needs: "51"`, 217
  cases): full replay against `VimState` (buffer/cursor/mode/registers).
* **Config** (`needs: "21"`, 6 cases): `replay_full` uses Will's shipped
  ideavimrc (`jj` escape, `<Space>` Nop, `<leader>ur`, `<Esc>`) and
  asserts buffer/cursor/mode/registers.
* **Visual / search / ex** (`needs: "52"`, 54 cases): `replay_full`
  replays every case against `VimState` with the shipped config
  (`ignorecase`+`smartcase`, LazyVim `n`/`N`, `>gv`/`<gv`, shipped search
  options). 48 pass; the six remaining engine divergences are listed in
  `KNOWN_VISUAL_SEARCH_GAPS` and are replayed as pinned expected failures
  (see below).

No `#[ignore = "needs #N"]` groups remain (#849): `cargo test -p
kestrel-vim-corpus` exercises all 599 cases. `replay_full` no longer
stubs out `unimplemented!()`. `VimState::visual_selections()` does not
expose the raw visual anchor, so the harness reconstructs the exact
anchor from selection ranges + head cursor for charwise/block selections
and checks the anchor line for linewise selections (the public range
does not encode a linewise anchor column).

## Known engine gaps (#849 slice 1)

These `needs: "52"` cases are exercised and expected to fail; remove an
entry from `KNOWN_VISUAL_SEARCH_GAPS` in the same change that fixes the
engine bug. Details (expected/actual/likely file) are in the list and the
PR body.

| Case | Current engine mismatch | Likely file |
|---|---|---|
| `ex-suball-001` | `:%s` leaves cursor 0; expected 6 (last changed line) | `crates/vim/src/ex.rs` `execute_substitute` |
| `search-dn-001` | `?foo<CR>dn` deletes backward to the previous match (cursor 17); expected forward delete to the next match (cursor 21) | `crates/vim/src/state.rs` `feed_mapped` |
| `search-gn2-001` | visual `gn` replaces anchor (17); expected extend from anchor 6 | `crates/vim/src/state.rs` `do_gn`/`gn_target` |
| `search-vis-q-001` | visual `?` ignored (cursor 29); expected cursor 21, anchor 29 | `crates/vim/src/state.rs` `dispatch_visual` |
| `search-vis-n-001` | visual `?` ignored, selection 29..31; expected anchor/cursor 29 | `crates/vim/src/state.rs` `dispatch_visual` |
| `vis-vip-001` | visual `ip` head at 26, anchor 0; expected head 16, anchor 2 | `crates/vim/src/state.rs` `select_text_object` |

## Assumptions baked into expectations

* `shiftwidth = 4` for `>>`/`<<`/visual shift (not set in the config excerpt;
  verify against the IdeaVim default in #51).
* `commentstring = "// %s"` for commentary cases (corpus buffers are
  language-neutral; a filetype-aware implementation will need per-language
  comment tokens — these cases pin the `//` behaviour).
* `o`/`O`/insert `<CR>` indent like the editor's Enter in buffers whose
  file name detects a known language (#595: an opener-ended line gains
  one shiftwidth, a closer-first remainder dedents one level, otherwise
  the line's indent is copied — via `kestrel_syntax::indent::suggest_indent`).
  Corpus cases carry no file name and the replay harness sets none, so
  they pin the legacy behaviour (copy-indent for `o`/`O`, a bare break
  for `<CR>`); `cc` retains the deleted line's indent (probed against
  Vim 9.1 with `autoindent`).
* Yank leaves the cursor on the first yanked character closest to the
  start of the buffer (motion "linewise yanks keep the column on the
  first yanked line); `<Esc>` from Insert/Replace steps the cursor back
  one even when nothing was typed (both probed against Vim 9.1; several
  #51 expectations were corrected to match — see the `notes` fields).
* Search excludes a match starting at the cursor (standard Vim `n`
  behaviour); `wrapscan` is on.
* LazyVim direction rule: after a `?` search, `n` still goes **forward**
  and `N` backward (the config's `v:searchforward` expr maps, `zv` fold
  side-effect is out of corpus scope — only buffer/cursor/mode are pinned).
* Linewise registers carry a trailing `"\n"`; charwise registers do not.

## Known-uncertain semantics (flagged `verify:` in the data)

`iw` on whitespace,
surround cursor placement, visual-object head position, block-insert cursor
after `<Esc>`, `cc` indent retention, undo cursor placement, mini-ai
nearest-pair choice between pairs, argtextobj separator and quote-aware
splitting, `:`-goto column, and empty insert/replace (`i<Esc>`, `R<Esc>`
with no typing).

## Deliberately out of scope

* IntelliJ `<Action>(...)` mappings (`<leader>ff`, `<C-s>` SaveAll, …):
  editor-external actions, not buffer semantics. `<leader>ur` is included
  only because its buffer effect (none) is pinnable.
* `H`/`M`/`L`: viewport-dependent; the corpus has no viewport model yet.
* Fold opening (`zv` in the `n` mapping), highlight clearing side effects,
  clipboard integration beyond register contents: no corpus fields for
  them; noted where relevant.

## Lighting cases up

1. Fix the engine divergence in the owning crate (the six #52 gaps above
   point at `crates/vim/src/{state,ex}.rs`).
2. Replaying and removing the entry from `KNOWN_VISUAL_SEARCH_GAPS` is the
   whole test-side change; the test fails if a listed case starts passing
   or an unlisted one regresses.
3. If a case expectation turns out wrong, fix the **data** only with a
   `notes` entry citing the Vim/plugin-manual behaviour — never bend a
   case to match a buggy engine. Regenerate via the script (edit the
   generator, not the JSON).
