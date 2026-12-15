# kestrel-bench — perf harness

Criterion benchmarks and the deterministic fixtures behind them. Two bench
targets: `core` (pre-existing micro-benches) and `workloads` (realistic
editor sessions, below). CI's bench smoke (`cargo test -p kestrel-bench
--benches`) proves every bench compiles and runs once; running the full
suite is a deliberate, slower act:

```sh
cargo bench -p kestrel-bench --bench workloads                # all workloads
cargo bench -p kestrel-bench --bench workloads -- typing      # one workload
cargo bench -p kestrel-bench --bench workloads -- --sample-size 10 --measurement-time 3
```

## Workloads

Fixtures are generated in code — no fixture files, no network, no RNG
crate — so every machine benches identical bytes. See the rustdoc in
`src/workloads.rs` for the exact generators; the full-scale constants are
`LARGE_CODE_LINES`, `LARGE_LOG_BYTES`, `LARGE_TREE_FILES` and
`RECORDED_SESSION_KEYSTROKES`.

| Bench | Models | Scale | Frame path |
|---|---|---|---|
| `workloads/typing_replay_1000_keystrokes` | Recorded session (inserts, backspace/delete, newline, tab) replayed through `Buffer::insert/delete`, starting mid-file | 1,000 keystrokes into a 1,000-line TS file | yes |
| `workloads/scroll_sweep_100k_lines` | Scroll sweep reading a 48-line viewport via `Buffer::line` per frame | 100k-line Rust file | yes |
| `workloads/open_100mb_log_chunked` | Large-file open: chunked append into the rope (ARCHITECTURE.md large-file mode) | 100 MB log, 64 KiB chunks | no |
| `workloads/multi_cursor_edit_1000_cursors` | Simultaneous insert at many cursors (right-to-left edit over `SelectionSet` heads) | 1,000 cursors in a 100k-line Swift file | yes |
| `workloads/fuzzy_search_50k_paths` | File-finder keystroke: fuzzy-score every non-ignored path | 50k-file tree | yes |
| `workloads/log_search_10mb` | Project text search: count lines containing `ERROR` | 10 MB log slice (CI-friendly subset of the 100 MB fixture) | no |

The multi-cursor bench builds its `SelectionSet` in setup (1000 separate
`add` calls, each re-sorting, is not the per-frame cost being measured);
the timed region is the edit transaction itself.

## Budgets

`budgets.toml` (consumed by the CI bench gate in #29) lists one
`[[bench]]` table per benchmark, using the schema already established by
the `index/*` and `buffer/*` entries:

```toml
[[bench]]
name = "workloads/typing_replay_1000_keystrokes"  # exact criterion name
max_ns_per_iter = 5000000                         # ceiling per iteration, GitHub runners
```

Which benches count as frame-path for the gate's 5% regression rule is
the table's "Frame path" column above; the toml schema itself carries
only the absolute ceiling.

Rules:

- The `BenchBudget` consts in `src/workloads.rs` are the source of truth.
  Benches reference them by name (`c.bench_function(TYPING_REPLAY_BUDGET.name, …)`),
  and a unit test (`budgets_toml_mirrors_the_consts`) fails if
  `budgets.toml` drifts from the consts. Change both together.
- Ceilings target shared GitHub-hosted runners, so they are deliberately
  loose (≈10–50× the measured developer-machine means). Tighten from recorded baselines
  in the gate job, not by guessing. Overriding the gate needs the process
  in ARCHITECTURE.md ("Benchmark gate in CI").

## Determinism

`typing_session(seed, n)` uses a 20-line SplitMix64-style PRNG defined in
`workloads.rs`, so the harness needs no RNG dependency and every seed is
reproducible forever. Property tests (proptest, dev-only) assert the
invariants that matter: fixture line/byte counts at any size, and that
replaying a session through `Buffer` always lands on exactly the text a
naive `Vec<char>` model produces.

Nothing here parses untrusted input (scripts are typed values built in
code), so no fuzz target applies to this crate.
