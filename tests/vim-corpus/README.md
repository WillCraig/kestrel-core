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
| `corpus.json` | 592 cases (generated; checked in) |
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
| `motions` | core motions, counts, grapheme/empty-buffer edges | live subset via `kestrel-editor::movement`; `e`/`E`/`ge`/`f`/`F`/`t`/`T`/`;`/`,`/`%`/`{`/`}` live via `kestrel-vim::motion` (#22, landed in #87); `{n}\|` deferred (#22) |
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

* **Mode transitions** (`live_mode`, ~448 cases): keys are fed through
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
* **Engine motions** (`needs: "22"`, 64 cases): `e E ge gE W B f F t T ; , % { }`
  and punctuation-word variants, replayed against `kestrel-vim::motion`
  (`parse_motion`/`apply_motion` with a threaded `MotionContext`). The three
  `{n}|` column cases stay behind `#[ignore = "needs #22"]` because the
  engine does not parse `|` yet. (When #87 landed, this replay corrected
  nine hand-written expectations — paragraph motions land on the empty
  line, `%` from inside brackets jumps to the next bracket's match.)

Everything else is gated by one `#[ignore = "needs #N"]` test per issue in
`tests/replay.rs`. The schema test still validates every case (counts,
unique ids, cursor bounds, `lc` consistency, category minimums), so the
data stays honest while the engine catches up.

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

1. Land the owning issue (#22/#51/#52/#21/#98) in `kestrel-vim`.
2. In `tests/replay.rs`, replace `replay_full`'s `unimplemented!` with a
   real interpreter over the engine API (buffer + cursor + mode +
   registers + selection anchor), asserting every `expect_*` field.
3. Delete that issue's `#[ignore]` test or split it per category.
4. If a case expectation turns out wrong, fix the **data** only with a
   `notes` entry citing the Vim/plugin-manual behaviour — never bend a
   case to match a buggy engine. Regenerate via the script (edit the
   generator, not the JSON).
