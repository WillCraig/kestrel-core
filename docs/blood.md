# Blood support plan

Blood (Kit Langton, [blood-lang.org](https://blood-lang.org/)) is one of
Kestrel's seven launch languages, but its compiler is not public yet.
This page is the checklist that turns "add Blood" into a one-PR job when
it ships, and records what exists in the meantime.

## Status today (2026-12-15)

- **No tree-sitter grammar exists.** Checked crates.io (no
  `tree-sitter-blood` crate) and GitHub (no grammar repository).
- **No public syntax docs or code samples.** blood-lang.org states
  "The Blood compiler and language docs land next week"; the live pages
  cover only the five shipped CLI tools (bgrep, bfd, bdu, bjq, bawk).
  The one public syntax data point is the changelog's stdlib-style
  `std.text.push_byte` call.
- **Registry slot:** `Language::Blood` with
  `GrammarStatus::AwaitingUpstream` (`.blood` extension assumed —
  *confirm when the compiler ships*). Deliberately **not** in
  `LanguageRegistry::builtin()` as a tree-sitter definition.
- **Fallback highlighting exists:** `crates/syntax/src/languages/blood.rs`
  is a single-pass lexer producing the same `HighlightSpan`/`Scope`
  output as tree-sitter languages, exposed via
  `LanguageRegistry::fallback_highlight(Language::Blood, source)`.
  It handles comments, strings/escapes, char literals, numbers,
  operators, `@attributes`, calls/properties/types by lexical shape,
  and a small keyword table (`KEYWORDS` / `CONTROL_KEYWORDS` in that
  file). **Every keyword is provisional** — guessed from universal
  systems-language vocabulary, not from Blood docs (there are none).
  Note `unsafe` is deliberately absent: the site advertises "zero
  `unsafe`". Golden test: `crates/syntax/tests/fixtures/blood.txt`;
  fuzz target: `fuzz/fuzz_targets/syntax_blood.rs`.

## When the compiler ships: checklist

1. **Confirm the basics from primary docs:** file extension (is it
   really `.blood`?), keyword list, comment/string forms, and whether
   an official (or community) tree-sitter grammar exists.
2. **License gate (LICENSING.md):** grammar crate or vendored grammar
   must be MIT / Apache-2.0 / BSD / ISC / Zlib. Justify any new
   dependency in the PR; `deny.toml` must pass. Never copy queries
   from Zed (GPL/AGPL) — write fresh ones against the grammar's
   node-types, like the other six languages.
3. **iOS build check:** tree-sitter grammars are C scanners compiled
   into the XCFramework. Confirm the grammar builds for iOS targets
   (no platform-specific C beyond the extern scanner API).
4. **Wire it:** replace the fallback module contents with a
   `definition()` in the `languages/rust.rs` shape, add
   `queries/blood/highlights.scm`, list it in `builtin_definitions()`,
   flip `grammar_status()` to `Ready`, update the tests that assert
   Blood is unregistered (`parser.rs`, `languages/blood.rs`).
5. **Tests:** golden fixture with *real* Blood code (regenerate and
   review every span), property-test invariants already cover the
   tree-sitter path via the shared harness.
6. **Bench:** point the `syntax/blood/fallback_highlight_5k_lines`
   bench at the real parser (rename to `parse_highlight_5k_lines`
   for consistency) and update its budget.
7. **LSP slot (issue #41):** add Blood's server command once known
   (remote host, per ARCHITECTURE.md).
8. **Tasks slot (issue #26):** add default build/run tasks once the
   compiler CLI is known (e.g. `blood build/run/test` — TBD).
9. **Editor integration:** `kestrel-capi` should call
   `fallback_highlight` for Blood only until step 4 lands, then the
   normal parser path. Update ARCHITECTURE.md's language matrix and
   delete the provisional keyword table with the fallback lexer.
