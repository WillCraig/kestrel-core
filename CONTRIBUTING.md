# Contributing to kestrel-core

Most work here is done by parallel coding agents. These rules keep 50 of them from colliding.

## The rules

1. **Issue first.** Every change starts from a GitHub issue. No issue, no PR.
2. **One issue per branch.** Create the branch from the issue:
   ```sh
   gh issue develop <N> --name <N>-short-slug --base main --checkout
   ```
3. **`Closes #N` in the PR body** so the issue closes on merge.
4. **Stay in your lane.** Touch only the crate(s) and files the issue names. If you must change a
   shared type in another crate, keep it additive and say so in the PR.
5. **Small PRs.** Aim for under ~500 changed lines. Split if bigger.
6. **Tests required.** Every PR adds or updates tests that prove the behaviour.
7. **Benchmarks for perf-sensitive code.** Anything on the edit, layout, render, search or parse path
   adds or updates a criterion bench in `crates/bench` and reports before/after numbers in the PR.
8. **No Zed code.** Zed is GPL/AGPL; Kestrel is MIT. Read LICENSING.md. Ideas yes, code no.
9. **Permissive dependencies only.** MIT/Apache/BSD/ISC/Zlib. Justify every new dependency in the PR.
10. **Fuzz untrusted input.** Any parser of external bytes (LSP, remote protocol, terminal output, files) gets a cargo-fuzz target in fuzz/.
11. **Document it.** rustdoc on every public item; update ARCHITECTURE.md when a design or contract changes.
12. **Respect blockers.** If an issue says "Blocked by #N", don't start until #N is merged.

## Before pushing

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p kestrel-bench --benches   # bench smoke
```

### CI paused — local gates are the gate (2026-12-17)

Automatic GitHub Actions CI is **paused as of 2026-12-17 per Will** because of
GitHub-hosted runner queue times and pre-existing reds (#858, #859). Every
workflow in `.github/workflows/` is `workflow_dispatch` manual only; the original
triggers are preserved commented-out directly under `on:` — uncomment them to
re-enable automatic CI when runners are back. The speed fixes from #856 are
already in place, but their cache-hit/compile behavior is unproven until then.

While paused, the gate is the local Delvargo gate:

```sh
flock /tmp/kestrel-core-gate.lock sh -c '
  CARGO_INCREMENTAL=0 cargo fmt --all --check &&
  CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings &&
  CARGO_INCREMENTAL=0 cargo test --workspace
'
```

Also run the bench smoke (`cargo test -p kestrel-bench --benches`) and the daemon
check (`cargo run -q -p kestrel-remote -- --version`). Heavy cargo work is
serialized on `/tmp/kestrel-core-gate.lock`; re-gate the combined `main` after
merges while parallel work is landing.

Known reds, not deleted/weakened/ignored:
- #858 — macOS daemon-watch test `remote::tests::daemon_shuttle_write_read_list_stat_search_and_watch`
  flake at `crates/capi/src/remote.rs:4513` (fix/verify when CI returns).
- #859 — bench gate ~50m median and pre-existing budget breaches (re-baseline/budget
  decision needed when CI returns; gate not weakened).

## Labels

- `area:<crate>` — which crate the work lives in
- `wave:1|2|3` — wave 1 has no blockers and can start now
- `risk:1|2|3|5` — 1 trivial, 2 contained, 3 behaviour change, 5 could break or hard to undo
- `effort:S|M|L`
