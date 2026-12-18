# tear property testing (replaces proptest)

Will's decision on Dec 18 2026: replace proptest with [tear](https://github.com/anomalyco/tear) across the workspace.

## Pin and dependency policy

- `tear-pbt` is a **dev-dependency only** (workspace `[workspace.dependencies]`), pinned to exact rev `f9bddf967ee934732c6a7ea195ea71b1dd962e3a`, MIT licensed, from `https://github.com/anomalyco/tear`.
- `Cargo.lock` pins that exact rev; proptest and its transitive dev-dependencies were removed from the lockfile.
- `deny.toml` has an explicit, documented exception: `allow-git = ["https://github.com/anomalyco/tear"]` plus `required-git-spec = "rev"`; `unknown-git` stays `"deny"` (no blanket allow). Cargo-deny cannot pin a commit in `allow-git`, so `required-git-spec = "rev"` rejects branch/tag specs and the lockfile pins the reviewed commit; revisit when tear reaches crates.io or when moving the rev (re-review licence/source/API and update both the pin and comment).
- `cargo-deny` is not installed on the Delvargo build host; the config was validated statically (TOML parse + keys) and has not been run through `cargo deny check` here.

## How the tests run

Every migrated property is a normal `#[test]` using tear's `property(...)` builder (or `#[tear_pbt::test]`), with the historical proptest case count set explicitly via `.runs(N)` and `failure_dir("none")`. Nothing is `#[ignore]`d: the bounded cases run in `cargo test --workspace`.

- Deeper search: `PBT_PROFILE=nightly cargo test --workspace` (1000 runs per property; the env profile overrides per-property runs).
- Single replay: `PBT_REPLAY=tpbt2_... cargo test --workspace -- <test> --exact` (or the command tear prints).
- Manual workflow: `.github/workflows/tear.yml` is `workflow_dispatch` only (`bounded` or `nightly`); CI stays paused/manual-only by Will's call — no automatic triggers were re-enabled.

Pilot properties retained and un-ignored (additional to the 179 replacements; default `pr` profile 100 runs):

- `crates/editor/tests/buffer_undo_tear.rs` — `buffer_edits_and_undo_redo_match_string_oracle` (standalone undo/redo vs String oracle) and `grouped_typing_edits_match_oracle_and_undo_redo_endpoints` (typing-grouping + endpoints).
- `crates/vim/tests/vim_sequence_tear.rs` — `random_vim_key_sequences_never_panic`.

## Parity summary

- **Migrated: 179 / 179** existing proptest properties across all 19 crates that had proptest dev-dependencies (plus integration test targets).
- **Kept on proptest: 0.**
- **Not-yet-migratable: 0.**
- Same files and test function names in place; only the generators/assertion harness moved to tear. No property assertion was removed or weakened.
- Seven `.proptest-regressions` seed files were removed because proptest is gone; their minimized seeds are pinned as tear `.example(...)` cases on the corresponding properties (buffer anchor, capi FFI sequence, editor robustness, search project, syntax incremental, text wrap, vim bridge sequence).

### Generator mapping policy

- Scalar ranges: proptest `a..b` -> tear inclusive `a..=b-1`; proptest `a..=b` -> tear `a..=b`. Collection length ranges keep the same bounds (`0..N` remains `0..N`, `a..=b` remains `a..=b`).
- `any::<String>()` (proptest default collection size up to ~100) -> `gens::string().max_len(128)` (or the task-specific bound, e.g. 512/4096 where the body takes a prefix); `Vec<u8>` default -> `gens::bytes_len(0..256)` (widened); exact regex charsets are built with `gens::string_of(gens::constant_from(...), len)`.
- `any::<f32>()`/`any::<f64>()` -> `gens::f32()/f64()` with `allow_nan(true).allow_infinity(true)` then the same finite/non-negative filters, so special values are still generated and filtered.
- Tear's `gens::char()/string()` uses a simplicity-ordered Unicode table covering all Unicode scalar values with edge bias, so sampling distributions differ from proptest's uniform `any::<char>()`; coverage is not narrowed. Choice-tape shrinking replaces proptest shrinking; syntax parse tests keep their 5s deadline and bounded shrink trials (512).
- Pinned examples (`.example`) run before random trials; all property tests still run their full historical case count.

### Full property mapping

| # | Crate | Property (file::test, now tear) | Generator coverage (proptest -> tear) | Cases |
|---:|---|---|---|---:|
| 1 | `bench` | `crates/bench/src/gate.rs::parsers_never_panic_on_arbitrary_bytes` | Vec<u8> default 0..100 -> bytes_len(0..256) (widened) | 256 |
| 2 | `bench` | `crates/bench/src/gate.rs::compare_invariants_hold` | base/head_raw 1..1_000_000 -> u64_range(1..=999_999); half_pct 0..20 -> u64_range(0..=19); frame -> bool() | 256 |
| 3 | `bench` | `crates/bench/src/workloads.rs::code_fixture_has_requested_lines` | kind one_of 3 -> constant_from; lines 0..600 -> usize_range(0..=599) | 256 |
| 4 | `bench` | `crates/bench/src/workloads.rs::log_fixture_covers_requested_bytes` | bytes 0..200_000 -> usize_range(0..=199_999) | 256 |
| 5 | `bench` | `crates/bench/src/workloads.rs::replay_matches_string_model` | seed u64 -> u64_range(MIN..=MAX); n 0..400 -> usize_range(0..=399) | 256 |
| 6 | `buffer` | `crates/buffer/src/anchor.rs::anchors_track_naive_model` | initial vec(small_char,0..20); ops vec(op_strategy,0..40); specs vec((0..45,0..30,bool),0..10) -> char_range(a..=c), inclusive scalar ranges; proptest regression seed pinned via .example | 256 |
| 7 | `buffer` | `crates/buffer/src/anchor.rs::resolution_is_monotone_and_bounded` | initial vec(small_char,0..20); ops vec(op_strategy,0..40) -> same (small_char = char_range a..=c) | 256 |
| 8 | `buffer` | `crates/buffer/src/anchor.rs::batch_resolve_matches_individual_resolve` | initial vec(small_char,0..20); ops vec(op_strategy,0..40) -> same | 256 |
| 9 | `buffer` | `crates/buffer/src/index.rs::conversions_match_oracle_for_every_offset` | interesting_text vec(12-char alphabet incl astral/combining,0..=48) -> constant_from same, 0..=48 | 256 |
| 10 | `buffer` | `crates/buffer/src/index.rs::arbitrary_offsets_snap_and_clamp_like_oracle` | interesting_text + 4x any::<usize>() -> usize_range(MIN..=MAX) | 256 |
| 11 | `buffer` | `crates/buffer/src/lib.rs::line_ending_counts_survive_random_edits` | initial [a\r\n]{0,24}; ops vec((u8 0..3,u32 0..24,u32 0..8,[a\r\n]{0,6}),1..24) -> string_of({a,\r,\n},0..=24); (u8_range 0..=2,u32_range 0..=23,u32_range 0..=7,string 0..=6), len 1..24 | 256 |
| 12 | `buffer` | `crates/buffer/src/load.rs::load_arbitrary_bytes_invariants` | Vec<u8> default 0..100 -> bytes_len(0..256) (widened) | 256 |
| 13 | `buffer` | `crates/buffer/src/load.rs::utf8_roundtrips` | [a-zA-Z0-9 \r\n]* -> string_of same 63-char alphabet, 0..=128 | 256 |
| 14 | `capi` | `crates/capi/src/editor.rs::prop_highlight_installs_never_panic` | lang vec(char!=NUL,0..20); raw_spans vec((u32,u32,u32),0..6) -> char filter + full u32 ranges | 256 |
| 15 | `capi` | `crates/capi/src/editor.rs::prop_utf16_selection_never_panics` | text vec(char!=NUL,0..40); a,b u32 -> same + full u32 ranges | 256 |
| 16 | `capi` | `crates/capi/src/editor.rs::prop_handle_command_any_code_never_panics` | code i32; insert bool -> i32 full range; bool() | 256 |
| 17 | `capi` | `crates/capi/src/editor.rs::prop_event_queue_fifo` | messages vec(vec(char,0..20),0..8) -> same with gens::char() | 256 |
| 18 | `capi` | `crates/capi/src/lib.rs::prop_insert_checked_invariants` | bytes Vec<u8> default 0..100 -> bytes_len(0..256) (widened); idx 0..64 -> usize_range(0..=63) | 256 |
| 19 | `capi` | `crates/capi/src/lib.rs::prop_text_checked_roundtrips` | s vec(char,0..200) -> vec(char,0..200) | 256 |
| 20 | `capi` | `crates/capi/src/lib.rs::prop_status_code_roundtrip` | code i32 -> i32_range(MIN..=MAX) | 256 |
| 21 | `capi` | `crates/capi/src/lib.rs::prop_ffi_insert_never_panics` | s vec(char!=NUL,0..50); idx 0..4 -> char filter; usize_range(0..=3) | 256 |
| 22 | `commands` | `crates/commands/src/keymap.rs::keystroke_display_parse_roundtrip` | 4 bools + one_of 10 keys -> 4x bool() + constant_from keys | 256 |
| 23 | `commands` | `crates/commands/src/keymap.rs::sequence_parse_never_panics_and_roundtrips` | "."* -> string().max_len(128).filter(no newline) (same no-newline Unicode) | 256 |
| 24 | `commands` | `crates/commands/src/keymap.rs::predicate_parse_never_panics_and_roundtrips` | any String -> string().max_len(128) | 256 |
| 25 | `commands` | `crates/commands/src/keymap.rs::json_load_never_panics` | any String -> string().max_len(128) | 256 |
| 26 | `commands` | `crates/commands/src/keymap.rs::dispatcher_pending_is_always_a_prefix` | vec(keystroke_strategy,0..40) -> same | 256 |
| 27 | `commands` | `crates/commands/src/palette.rs::query_invariants` | ops vec((0..POOL+1,0..5),0..10); query [a-zA-Z .]{0,6}; limit 0..=8 -> usize_range(0..=POOL),u64_range(0..=4); string_of same charset 0..=6; usize_range(0..=8) | 64 |
| 28 | `commands` | `crates/commands/src/palette.rs::export_import_preserves_ranking` | ops vec((0..POOL,0..5),0..10); query [a-z]{0,5} -> usize_range(0..=POOL-1),u64_range(0..=4); string_of a-z 0..=5 | 64 |
| 29 | `editor` | `crates/editor/src/edit.rs::batch_matches_applying_from_end_and_undo_roundtrips` | arb_text {a,b,c,space,\n,é} vec0..40; arb_op 5-way; raw_selections vec((u16,u16),0..5) -> same, full u16 ranges | 256 |
| 30 | `editor` | `crates/editor/src/find.rs::literal_matches_naive_reference_across_windows` | arb_text vec(12 pieces,0..28).concat; arb_needle vec(12 pieces,1..4); bools -> constant_from same | 256 |
| 31 | `editor` | `crates/editor/src/find.rs::replace_all_literal_matches_str_replace_and_undoes` | arb_text; arb_needle; arb_replacement {x,y,space,é} vec0..5 -> same | 256 |
| 32 | `editor` | `crates/editor/src/find.rs::regex_matches_crate_oracle_on_small_texts` | text vec({a,b,A,1,space,\n,é},0..24); pattern_index 0..6; case_sensitive -> usize_range(0..=5) | 256 |
| 33 | `editor` | `crates/editor/src/find.rs::add_next_cycles_through_all_occurrences` | arb_text -> same constant_from alphabet | 256 |
| 34 | `editor` | `crates/editor/src/find.rs::find_results_are_valid_ranges` | arb_text; arb_needle -> same | 256 |
| 35 | `editor` | `crates/editor/src/fold.rs::install_always_yields_laminar_sorted_leveled_folds` | raw vec(gen_range,0..40); close_line 0..60; count 0..5 -> usize_range(0..=59),usize_range(0..=4); gen_range ranges 0..=499/0..=49/0..=59 | 128 |
| 36 | `editor` | `crates/editor/src/fold.rs::arbitrary_actions_keep_hidden_disjoint_and_deterministic` | raw vec(gen_range,0..20); actions vec((action,0..50,0..4),0..30) -> constant_from 13 actions; usize_range(0..=49/0..=3) | 128 |
| 37 | `editor` | `crates/editor/src/fold.rs::remap_matches_independent_model_on_ascii` | gen_text [a-z]{1,8}x1..7+\n; edit_start/end 0..80; inserted [a-z\n]{0,6}; raw_folds vec((0..80,0..80),0..8); manual_bit -> char_range a..=z, 1..=8; usize_range(0..=79), string_of 0..=6 | 128 |
| 38 | `editor` | `crates/editor/src/frame.rs::arbitrary_docs_and_viewports_round_trip` | docs_strategy(8 tokens vec0..24, lines0..6); first_row/row_count 0..8; width_bits u32; wrap -> usize_range(0..=7), full u32, bool | 128 |
| 39 | `editor` | `crates/editor/src/frame.rs::handle_insert_undo_round_trip` | docs_strategy; raw_pos 0..40 -> usize_range(0..=39) | 128 |
| 40 | `editor` | `crates/editor/src/frame.rs::arbitrary_fold_ranges_and_viewports_never_emit_hidden_rows` | docs_strategy; ranges vec((0..8,0..8),0..4); first/row_count 0..10; width_bits u32; wrap; close_all -> inclusive ranges + bools | 128 |
| 41 | `editor` | `crates/editor/src/movement.rs::apply_motion_folded_no_hidden_equals_apply_motion` | text_and_pos (24 pieces vec0..40 + 0..64); any_motion 14; goal option 0..32 -> option(usize_range(0..=31)), constant_from motions | 256 |
| 42 | `editor` | `crates/editor/src/movement.rs::apply_motion_folded_never_lands_on_hidden_lines` | text_and_pos; any_motion; goal option 0..32; raw_ranges vec((0..64,1..16),0..4) -> usize_range(0..=63),usize_range(1..=15) | 256 |
| 43 | `editor` | `crates/editor/src/movement.rs::grapheme_moves_are_bounded_boundaries_and_roundtrip` | text_and_pos -> same | 256 |
| 44 | `editor` | `crates/editor/src/movement.rs::line_moves_bracket_the_position` | text_and_pos -> same | 256 |
| 45 | `editor` | `crates/editor/src/movement.rs::word_forward_always_advances_and_terminates` | text_and_pos -> same | 256 |
| 46 | `editor` | `crates/editor/src/movement.rs::word_backward_inverts_word_forward_on_starts` | text_and_pos -> same | 256 |
| 47 | `editor` | `crates/editor/src/movement.rs::vertical_moves_keep_goal_and_stay_bounded` | (text_and_pos, goal_in 0..8) -> tuple(usize_range(0..=7)) | 256 |
| 48 | `editor` | `crates/editor/src/movement.rs::paragraph_moves_are_bounded_and_monotone` | text_and_pos -> same | 256 |
| 49 | `editor` | `crates/editor/src/movement.rs::movement_never_panics_on_arbitrary_positions` | text_and_pos -> same | 256 |
| 50 | `editor` | `crates/editor/src/undo.rs::replay_matches_returned_steps` | ops vec(8-branch op_strategy,0..110) -> one_of of same branches with u8/u16 inclusive ranges | 192 |
| 51 | `editor` | `crates/editor/src/undo.rs::tight_caps_keep_invariants` | ops vec(op_strategy,0..110) -> same | 192 |
| 52 | `editor` | `crates/editor/src/view.rs::random_fold_operations_keep_cursor_visible_and_anchors_current` | line_text [a-z]{0,5}x1..8; raw_folds vec((0..7,0..7),0..5); ops vec((u8 0..7,0..13,0..4,i8 0..4),0..30) -> string_of a-z 0..=5; inclusive ranges for all scalars | 96 |
| 53 | `git` | `crates/git/src/commit.rs::clean_is_idempotent_and_comment_free` | raw ".*" -> string().max_len(128).filter(no newline) | 256 |
| 54 | `git` | `crates/git/src/commit.rs::visible_text_survives_cleaning` | lines vec(".*",0..12) -> vec(no-newline string max128,0..12) | 256 |
| 55 | `git` | `crates/git/src/diff.rs::hunks_reconstruct_new_from_old` | old/new line_vec vec(index 0..6,0..24).map(LINE_POOL) -> vec(usize_range(0..=5),0..24) | 256 |
| 56 | `git` | `crates/git/src/diff.rs::identical_texts_have_no_hunks` | line_vec_strategy -> same | 256 |
| 57 | `git` | `crates/git/src/diff.rs::reversed_hunks_reconstruct_old` | old/new line_vec -> same | 256 |
| 58 | `git` | `crates/git/src/diff.rs::edits_of_a_text_reconstruct` | line_vec -> same | 256 |
| 59 | `git` | `crates/git/src/stage.rs::full_selection_reconstructs_new_empty_keeps_old` | old/new line_vec vec(index 0..5,0..20) -> vec(usize_range(0..=4),0..20) | 256 |
| 60 | `git` | `crates/git/src/stage.rs::subset_line_count_and_gap_invariant` | old/new line_vec; seed any u64 -> full u64_range | 256 |
| 61 | `git` | `crates/git/src/stage.rs::stage_then_unstage_full_selection_roundtrips` | old/new line_vec -> same | 256 |
| 62 | `lsp` | `crates/lsp/src/completion.rs::expansion_invariants` | snippetish vec(12-char alphabet,0..=48) -> string_of same, 0..=48 | 256 |
| 63 | `lsp` | `crates/lsp/src/completion.rs::refilter_invariants` | labels vec(snippetish,0..=12); query snippetish -> same | 256 |
| 64 | `lsp` | `crates/lsp/src/diagnostics.rs::overlap_is_symmetric_and_reflexive` | 4x 0usize..50 -> 4x usize_range(0..=49) | 256 |
| 65 | `lsp` | `crates/lsp/src/diagnostics.rs::stored_version_is_the_max_accepted` | versions vec(0i32..5,0..12); unversioned vec(bool,0..12) -> i32_range(0..=4); bool | 256 |
| 66 | `lsp` | `crates/lsp/src/diagnostics.rs::counts_sum_to_stored_total` | severities vec(0u8..6,0..20) -> u8_range(0..=5) | 256 |
| 67 | `lsp` | `crates/lsp/src/diagnostics.rs::diagnostics_survive_random_edits` | text vec(0u8..4,1..24); edits vec((0..24,0..4,bool),0..16) -> u8_range(0..=3); usize_range(0..=23),usize_range(0..=3),bool | 256 |
| 68 | `lsp` | `crates/lsp/src/navigation.rs::goto_normalization_preserves_order_and_count` | name [a-z0-9]{1,8}; n 0..6 -> string_of charset 1..=8; usize_range(0..=5) | 256 |
| 69 | `lsp` | `crates/lsp/src/navigation.rs::arbitrary_changes_yield_descending_nonoverlapping_plans_or_rejection` | edits vec((u32 0..20,u32 0..20,[a-z]{0,3}),0..8) -> u32_range(0..=19), string_of a-z 0..=3 | 256 |
| 70 | `lsp` | `crates/lsp/src/registry.rs::backoff_never_exceeds_cap` | base_ms/max_ms 0u64..10_000; attempt u32 0..64 -> u64_range(0..=9_999); u32_range(0..=63) | 256 |
| 71 | `lsp` | `crates/lsp/src/registry.rs::backoff_is_monotone_and_reaches_cap` | base_ms 1u64..100; extra_ms 0u64..10_000; max_attempt u32 0..32 -> inclusive ranges | 256 |
| 72 | `lsp` | `crates/lsp/src/registry.rs::find_root_is_always_an_ancestor` | marker_levels vec(bool,4); start_depth 0..4 -> vec(bool,4); usize_range(0..=3) | 256 |
| 73 | `lsp` | `crates/lsp/src/remote.rs::uri_mapping_roundtrips_any_suffix_under_root` | suffix [ -~]{0,40} -> string_of(char_range(space..=~),0..=40) | 256 |
| 74 | `lsp` | `crates/lsp/src/remote.rs::uri_mapping_leaves_foreign_values_unchanged` | text [ -~]{0,60} -> string_of char_range(space..=~), 0..=60 | 256 |
| 75 | `lsp` | `crates/lsp/src/remote.rs::path_roundtrips_through_file_uri` | path [ -~]{1,40} -> string_of char_range(space..=~), 1..=40 | 256 |
| 76 | `lsp` | `crates/lsp/src/remote.rs::json_mapping_outbound_is_idempotent` | text [ -~]{0,120} -> string_of char_range(space..=~), 0..=120 | 256 |
| 77 | `lsp` | `crates/lsp/src/remote.rs::encoder_matches_lossy_for_any_split` | bytes vec(u8,0..256); splits vec(0..256,0..8) -> bytes_len(0..256); vec(usize_range(0..=255),0..8) | 256 |
| 78 | `lsp` | `crates/lsp/src/transport.rs::arbitrary_bytes_never_panic` | data Vec<u8> default 0..100 -> bytes_len(0..256) (widened) | 256 |
| 79 | `lsp` | `crates/lsp/src/transport.rs::encoded_bodies_survive_arbitrary_chunking` | bodies vec([ -~]{0,120},0..6); splits vec(0..64,0..12) -> string_of 0..=120; vec(usize_range(0..=63),0..12) | 256 |
| 80 | `project` | `crates/project/src/fs.rs::convert_line_endings_invariants` | data vec(u8,0..256); target select [Lf,Crlf,Cr] -> bytes_len(0..256); constant_from | 256 |
| 81 | `project` | `crates/project/src/fs.rs::detect_and_convert_are_total` | data vec(u8,0..256) -> bytes_len(0..256) | 256 |
| 82 | `project` | `crates/project/src/fs.rs::fakefs_matches_flat_file_model` | ops vec((0u8..3,vec(u8,0..32),bool),0..24) -> u8_range(0..=2), bytes_len(0..32), bool | 256 |
| 83 | `project` | `crates/project/src/scan.rs::generated_trees_satisfy_invariants_and_stable_rescan` | files vec(rel_file_path,0..12); segment [a-c][a-c0-9_]{0,3}; path vec(seg,1..=3) -> char_range(a..=c)+string_of rest 0..=3; vec 1..=3 | 48 |
| 84 | `remote` | `crates/remote/src/exec.rs::chunked_decoding_matches_oneshot_lossy` | bytes vec(u8,0..=512); chunk_sizes vec(1..=64,0..=24) -> bytes_len(0..=512); vec(usize_range(1..=64),0..=24) | 256 |
| 85 | `remote` | `crates/remote/src/exec.rs::valid_utf8_survives_byte_by_byte` | text any String -> string().max_len(128) | 256 |
| 86 | `remote` | `crates/remote/src/fs.rs::daemon_resolve_never_escapes_or_panics` | raw any String -> string().max_len(128) | 256 |
| 87 | `remote` | `crates/remote/src/fs.rs::client_remote_path_never_escapes` | raw any String -> string().max_len(128) | 256 |
| 88 | `remote` | `crates/remote/src/pty.rs::decoder_matches_one_shot_lossy_for_any_split` | bytes vec(u8,0..256); splits vec(0..256,0..8) -> bytes_len(0..256); vec(usize_range(0..=255),0..8) | 256 |
| 89 | `remote` | `crates/remote/src/pty.rs::decoder_is_identity_on_valid_utf8_fed_byte_by_byte` | [\x00-\u{10FFFF}]{0,40} -> string().max_len(40) | 256 |
| 90 | `remote` | `crates/remote/src/pty.rs::batcher_concat_equals_one_shot_lossy` | bytes vec(u8,0..512); max_bytes 1..64; flush_every 1..9 -> bytes_len(0..512); usize_range(1..=63); usize_range(1..=8) | 256 |
| 91 | `render` | `crates/render/src/encode.rs::arbitrary_frames_round_trip` | damage vec(damage_strategy,0..6); primitives vec(primitive_strategy,0..10); any::<f32>() finite/nonneg filters; u32 -> gens::f32 allow_nan+inf filtered finite/>=0; one_of; u32 full | 256 |
| 92 | `render` | `crates/render/src/encode.rs::arbitrary_bytes_never_panic` | bytes vec(u8,0..300) -> bytes_len(0..300) | 256 |
| 93 | `render` | `crates/render/src/encode.rs::mutated_blobs_never_panic` | byte 0..64; value u8; cut 0..64 -> usize_range(0..=63); u8 full range | 256 |
| 94 | `search` | `crates/search/src/finder.rs::ops_match_model` | ops vec(op_strategy,0..24); idx 0..POOL.len(6); kind 0..7u32; time 0..4u64; flag bool -> inclusive scalar ranges, constant pool | 48 |
| 95 | `search` | `crates/search/src/finder.rs::query_invariants` | seed_paths vec(0..6,0..=6); query [abmrsxAB/_\.]{0,4}; limit 0..=6; touches vec((0..6,0..4u64,bool),0..6) -> string_of charset 0..=4; inclusive ranges | 48 |
| 96 | `search` | `crates/search/src/fuzzy.rs::match_indices_form_subsequence` | small_string vec(11-char alphabet,0..=9) x2 -> constant_from same, 0..=9 | 256 |
| 97 | `search` | `crates/search/src/fuzzy.rs::match_iff_subsequence` | small_string x2 -> same | 256 |
| 98 | `search` | `crates/search/src/fuzzy.rs::match_is_optimal` | small_string x2 -> same | 256 |
| 99 | `search` | `crates/search/src/fuzzy.rs::top_k_invariants` | query small_string; candidates vec(small_string,0..=8); k 0..=4 -> same | 256 |
| 100 | `search` | `crates/search/src/project.rs::smart_case_property` | pattern any String -> string().max_len(128) | 256 |
| 101 | `search` | `crates/search/src/project.rs::match_range_len_property` | start/len 0..1000 -> usize_range(0..=999) | 256 |
| 102 | `search` | `crates/search/src/project.rs::preview_replace_splices_ranges_property` | segments vec(([a-z ]{0,5},bool),0..8); replacement [x$]{0,4} -> string_of charsets 0..=5 / 0..=4 | 256 |
| 103 | `search` | `crates/search/src/project.rs::search_ranges_always_slice_to_the_pattern_property` | words vec(select 4 words,1..12) -> constant_from, 1..12; proptest regression example [alpha] pinned | 256 |
| 104 | `settings` | `crates/settings/src/jsonc.rs::generated_values_roundtrip` | Simple recursive depth3/nodes32/size4; leaf null/bool/i64(-1e12..1e12)/i32/16 frac/str vec char0..12; arrays/objects vec0..4 distinct keys -> gens::recursive_with_depth(leaf,3); inclusive leaf ranges; string/object vec same | 256 |
| 105 | `settings` | `crates/settings/src/jsonc.rs::parsing_arbitrary_text_never_panics` | vec(char,0..200).map String -> string().max_len(199) | 256 |
| 106 | `settings` | `crates/settings/src/jsonc.rs::parsing_token_soup_never_panics` | tokens vec(select 18 tokens,0..40).concat -> constant_from same, 0..40 | 256 |
| 107 | `settings` | `crates/settings/src/layers.rs::tab_width_precedence` | 3x 1..=32u32 + 2 bool -> u32_range(1..=32) + bool | 256 |
| 108 | `settings` | `crates/settings/src/layers.rs::language_deep_merge_holds` | user_tab 1..=32u32; tag 0..1000u32 -> u32_range(1..=32),u32_range(0..=999) | 256 |
| 109 | `settings` | `crates/settings/src/layers.rs::arbitrary_layer_text_never_panics` | vec(char,0..160).map String -> string().max_len(159) | 256 |
| 110 | `syntax` | `crates/syntax/src/brackets.rs::arbitrary_bytes_keep_invariants` | vec(u8,0..256) -> bytes_len(0..256) | 128 |
| 111 | `syntax` | `crates/syntax/src/brackets.rs::soup_pairs_are_well_formed` | soup vec(16-byte alphabet,0..200) -> constant_from same, 0..200 | 128 |
| 112 | `syntax` | `crates/syntax/src/brackets.rs::balanced_soup_matches_fully` | opens vec(select 3 open bytes,0..40) -> constant_from, 0..40 | 128 |
| 113 | `syntax` | `crates/syntax/src/fold.rs::arbitrary_bytes_keep_fold_invariants` | vec(u8,0..256) -> bytes_len(0..256) | 64 |
| 114 | `syntax` | `crates/syntax/src/highlight.rs::arbitrary_bytes_keep_span_invariants` | vec(u8,0..256) -> bytes_len(0..256) | 96 |
| 115 | `syntax` | `crates/syntax/src/highlight.rs::arbitrary_subranges_stay_clipped` | data soup vec(21-byte alphabet,0..200); start/end 0..220 -> constant_from same; usize_range(0..=219) | 96 |
| 116 | `syntax` | `crates/syntax/src/highlight.rs::ascii_soup_keeps_span_invariants` | data soup vec(21-byte alphabet,0..200) -> constant_from same, 0..200 | 96 |
| 117 | `syntax` | `crates/syntax/src/incremental.rs::edit_sequence_matches_fresh` | seed_text soup 0..40 bytes; edits vec((0..40,0..4,0..10),0..5) -> inclusive ranges; 5s parse deadline retained; max_shrink_trials 512; issue #809 seed pinned via .example | 24 |
| 118 | `syntax` | `crates/syntax/src/indent.rs::arbitrary_text_never_panics` | text ".{0,200}" no-newline; offset 0..400; lang_idx 0..8 -> string().max_len(200).filter(no newline); usize_range(0..=399); usize_range(0..=7) (Language::ALL has 9, same 8 sampled) | 96 |
| 119 | `syntax` | `crates/syntax/src/outline.rs::arbitrary_java_soup_keeps_invariants` | vec(u8,0..256) -> bytes_len(0..256) | 64 |
| 120 | `syntax` | `crates/syntax/src/parser.rs::incremental_reparse_matches_fresh_for_random_edits` | prefix/removed/suffix/inserted soup 0..32 bytes -> constant_from same, 0..32; 5s parse deadline retained; max_shrink_trials 512 | 64 |
| 121 | `tasks` | `crates/tasks/src/defaults.rs::detection_is_order_independent` | paths vec(any_path select 15 paths,0..16) -> constant_from same, 0..16 | 256 |
| 122 | `tasks` | `crates/tasks/src/defaults.rs::detection_has_no_duplicates_and_is_sound` | paths vec(any_path,0..16) -> same | 256 |
| 123 | `tasks` | `crates/tasks/src/problems.rs::arbitrary_text_never_panics_and_problems_are_well_formed` | any String (chars take 4096) -> string().max_len(4096) | 256 |
| 124 | `tasks` | `crates/tasks/src/problems.rs::chunked_feed_equals_one_shot` | parts vec([a-zA-Z0-9 :,.\-\[\]()'"/\n\t]{1,12},0..24) -> string_of same 79-char charset, 1..=12; vec 0..24 | 256 |
| 125 | `tasks` | `crates/tasks/src/problems.rs::strip_ansi_total_and_idempotent` | any String (chars take 512) -> string().max_len(512) | 256 |
| 126 | `tasks` | `crates/tasks/src/run_session.rs::capture_never_panics_and_freezes_on_finish` | chunks vec([a-z0-9 \n]{0,20},0..12); code any i32 -> string_of 38-char charset, 0..=20; i32 full range | 256 |
| 127 | `tasks` | `crates/tasks/src/spec.rs::substitute_never_panics` | template vec(char,0..48); vars hash_map(var_name[A-Z_]{1,5},string,0..4) -> vec(char,0..48); gens::hash_map(constant_from A-Z_,1..6,vec(char,0..48),0..4) | 256 |
| 128 | `tasks` | `crates/tasks/src/spec.rs::substitute_is_identity_without_dollar` | template vec(char!=$,0..48) -> char filter != $, 0..48 | 256 |
| 129 | `tasks` | `crates/tasks/src/spec.rs::expand_eliminates_known_vars` | template well_formed vec(13 tokens,0..8); file/root dollar_free vec(12 chars,0..12); line u32 -> constant_from, 0..8; same; u32 full | 256 |
| 130 | `tasks` | `crates/tasks/src/spec.rs::tasks_file_json_roundtrip` | tasks vec(task_spec(strings,args0..3,cwd option,btree_map var_name->string 0..2,group option),0..6) -> tear tuple/gen equivalents (same ranges) | 256 |
| 131 | `tasks` | `crates/tasks/src/spec.rs::parse_arbitrary_bytes_never_panics` | vec(u8,0..256) -> bytes_len(0..256) | 256 |
| 132 | `tasks` | `crates/tasks/src/test_results.rs::junit_xml_arbitrary_never_panics` | any String (chars take 4096) -> string().max_len(4096) | 256 |
| 133 | `tasks` | `crates/tasks/src/test_results.rs::console_arbitrary_never_panics` | any String (chars take 4096) -> string().max_len(4096) | 256 |
| 134 | `tasks` | `crates/tasks/src/test_results.rs::decode_entities_total` | any String (chars take 512) -> string().max_len(512) | 256 |
| 135 | `terminal` | `crates/terminal/src/vt.rs::arbitrary_bytes_never_panic_and_keep_invariants` | data vec(u8,0..4096); cols 1..40; rows 1..10; cap 0..40; new_cols/new_rows same -> bytes_len(0..4096); usize_range(1..=39/1..=9/0..=39) | 128 |
| 136 | `terminal` | `crates/terminal/src/vt.rs::printable_ascii_round_trip` | chars vec(char_range(space,~) filter != ESC,0..200) -> char_range+filter same | 128 |
| 137 | `terminal` | `crates/terminal/src/vt.rs::resize_reflow_preserves_logical_text` | chars vec(char_range(a,z),0..150); cols1/2 1..80; rows 1..6 -> char_range+vec same; usize_range(1..=79/1..=5) | 128 |
| 138 | `terminal` | `crates/terminal/src/vt.rs::feeding_is_associative_under_splitting` | data vec(0..10u8,0..300); split 0..300usize -> u8_range(0..=9); usize_range(0..=299) | 128 |
| 139 | `text` | `crates/text/src/layout.rs::clusters_partition_and_advances_sum_to_width` | token_line vec(index 0..8,0..24) -> vec(usize_range(0..=7),0..24) mapped to TOKENS | 128 |
| 140 | `text` | `crates/text/src/layout.rs::caret_boundaries_roundtrip` | token_line -> same | 128 |
| 141 | `text` | `crates/text/src/layout.rs::cache_second_pass_is_all_hits` | 2x token_line -> same | 128 |
| 142 | `text` | `crates/text/src/layout.rs::cache_never_exceeds_capacity` | lines vec(token_line,0..40) -> same | 128 |
| 143 | `text` | `crates/text/src/width.rs::end_of_line_maps_both_ways` | line_strategy vec(select 17 tokens,0..16); tab 1..9 -> constant_from,0..16; usize_range(1..=8) | 256 |
| 144 | `text` | `crates/text/src/width.rs::char_to_column_is_monotonic` | line_strategy; tab 1..9 -> same | 256 |
| 145 | `text` | `crates/text/src/width.rs::column_to_char_is_monotonic_and_floors` | line_strategy; tab 1..9 -> same | 256 |
| 146 | `text` | `crates/text/src/width.rs::grapheme_boundaries_round_trip` | line_strategy; tab 1..9 -> same | 256 |
| 147 | `text` | `crates/text/src/width.rs::byte_view_floors_to_grapheme_start` | line_strategy; tab 1..9 -> same | 256 |
| 148 | `text` | `crates/text/src/wrap.rs::prop_partition_and_mapping` | lines_strategy vec(line_strategy(14 tokens,0..14),0..12); width 1..=20; tab 2..=8; preserve bool -> constant_from same; inclusive ranges; regression seed pinned | 256 |
| 149 | `text` | `crates/text/src/wrap.rs::prop_incremental_edit_matches_rebuild` | lines/replacement lines_strategy; first 0..8; removed 0..4; width 2..=20; tab 2..=8 -> usize_range(0..=7/0..=3); inclusive; regression seed pinned | 256 |
| 150 | `theme` | `crates/theme/src/color.rs::hex_round_trips_for_any_color` | r,g,b,a u8 -> u8 full-range Arbitrary | 256 |
| 151 | `theme` | `crates/theme/src/color.rs::contrast_is_symmetric_bounded_and_self_is_one` | 6x u8 -> u8 full-range Arbitrary | 256 |
| 152 | `theme` | `crates/theme/src/color.rs::parse_hex_never_panics` | any String -> string().max_len(128) | 256 |
| 153 | `theme` | `crates/theme/src/model.rs::loader_and_resolver_never_panic_on_arbitrary_text` | any String -> string().max_len(128) | 256 |
| 154 | `theme` | `crates/theme/src/model.rs::loader_never_panics_on_arbitrary_bytes` | Vec<u8> default -> bytes_len(0..256) (widened) | 256 |
| 155 | `theme` | `crates/theme/src/model.rs::style_for_is_deterministic` | any String -> string().max_len(128) | 256 |
| 156 | `theme` | `crates/theme/src/model.rs::rule_less_theme_always_falls_back` | any String -> string().max_len(128) | 256 |
| 157 | `vim` | `crates/vim/src/bridge.rs::feeds_keep_editor_and_vim_texts_equal` | doc vec(u8,0..24) mapped {a,b,é,€,space}; keys vec(select 11 keys,1..12) -> vec(u8_range,0..24) mapped same; constant_from keys, 1..12 | 64 |
| 158 | `vim` | `crates/vim/src/bridge.rs::feeds_keep_fold_snapshot_keys_in_lockstep` | lines vec(select 6 lines,5..9); keys vec(select 11 keys,1..8) -> constant_from, same lengths | 32 |
| 159 | `vim` | `crates/vim/src/motion.rs::apply_never_panics_and_stays_in_bounds` | text vec(13-char alphabet,0..48); cursor 0..64; 29-way motion; count 0..6; goal 0..8 -> constant_from, full char for find/till; inclusive ranges | 256 |
| 160 | `vim` | `crates/vim/src/operator.rs::op_range_arbitrary_bounds_normalize_without_panicking` | text_chars vec({a,b,F,space,\n},0..32); a,b 0..64; linewise bool; op_pick 0..4 -> constant_from; inclusive ranges | 256 |
| 161 | `remote` | `crates/remote/src/client/backoff.rs::delay_never_exceeds_max` | attempt 0u32..10_000; frac any f64; initial_ms 0u64..10_000; max_ms 1u64..100_000; mult .5..4; jitter 0..2 -> inclusive ranges; f64 allow_nan+allow_infinity (same as any::<f64>()) | 256 |
| 162 | `remote` | `crates/remote/src/client/backoff.rs::next_delay_never_panics` | seed any u64 -> u64_range(MIN..=MAX) | 256 |
| 163 | `remote` | `crates/remote/src/client/channel.rs::arbitrary_bytes_never_panic` | vec(u8,0..512) -> bytes_len(0..512) | 256 |
| 164 | `remote` | `crates/remote/src/client/channel.rs::split_frames_decode_identically` | id any u64; split 0..64 -> u64 full; usize_range(0..=63) | 256 |
| 165 | `remote` | `crates/remote/src/client/host.rs::uname_parse_never_panics` | any String -> string().max_len(128) | 256 |
| 166 | `remote` | `crates/remote/src/client/host.rs::version_parse_never_panics` | any String -> string().max_len(128) | 256 |
| 167 | `remote` | `crates/remote/src/client/host.rs::shell_quote_roundtrips_through_unquote` | any String -> string().max_len(128) | 256 |
| 168 | `remote` | `crates/remote/src/client/host.rs::parent_dir_never_panics` | any String -> string().max_len(128) | 256 |
| 169 | `capi` | `crates/capi/tests/editor_vim_sequence_proptest.rs::random_ffi_sequences_never_panic` | doc vec(7 tokens,0..8); ops vec(12-branch one_of incl vec(char,0..20), u32/i32 ranges, bytes 0..24, 0..6 text),0..24 -> constant_from/same tear generators with inclusive ranges; regression seed pinned | 128 |
| 170 | `editor` | `crates/editor/tests/robustness_proptest.rs::random_sequences_keep_invariants` | initial vec(9-char alphabet,0..24); ops vec(12-branch one_of,0..40) -> constant_from alphabet; same op grammar; regression seeds pinned | 256 |
| 171 | `editor` | `crates/editor/tests/robustness_proptest.rs::random_sequences_with_wrap_keep_invariants` | initial vec(9-char alphabet,0..24); ops vec(op_strategy,0..40) -> same with wrap=true | 256 |
| 172 | `editor` | `crates/editor/tests/robustness_proptest.rs::random_sequences_with_indent_language_keep_invariants` | initial vec(9-char alphabet,0..24); ops vec(op_strategy,0..40); language select 9; wrap bool -> constant_from 9 languages, bool | 256 |
| 173 | `remote-proto` | `crates/remote-proto/tests/proptest_roundtrip.rs::request_roundtrips` | arb_request 20-branch one_of over text [a-zA-Z0-9_./ -]{0,24}, option, env vec, caps bools, u16 1..500, usize/option ranges -> constant_from text alphabet string 0..=24; inclusive ranges; same branch set | 256 |
| 174 | `remote-proto` | `crates/remote-proto/tests/proptest_roundtrip.rs::response_roundtrips` | arb_response 14-branch one_of -> same tear tuple/option/constant_from generators and inclusive ranges | 256 |
| 175 | `remote-proto` | `crates/remote-proto/tests/proptest_roundtrip.rs::any_bytes_never_panic` | vec(u8,0..256) -> bytes_len(0..256) | 256 |
| 176 | `remote-proto` | `crates/remote-proto/tests/proptest_roundtrip.rs::every_proper_prefix_needs_more_bytes` | req arb_request; cut 0..200 -> arb_request; usize_range(0..=199) | 256 |
| 177 | `remote-proto` | `crates/remote-proto/tests/proptest_roundtrip.rs::negotiation_is_the_intersection` | a,b caps -> caps() x2 | 256 |
| 178 | `vim` | `crates/vim/tests/bridge_sequence_proptest.rs::random_vim_feeds_keep_bridge_invariants` | doc two-line vec(select 10 tokens,0..10)x2; feeds vec(select ~100 feeds,0..16) -> constant_from same, 0..16; regression seed pinned | 128 |
| 179 | `vim` | `crates/vim/tests/bridge_sequence_proptest.rs::random_notation_strings_keep_bridge_invariants` | doc two-line tokens; feeds vec(vec(select 32 chars,0..6).map String,0..16) -> constant_from same; same lengths | 128 |

