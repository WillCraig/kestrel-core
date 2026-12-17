# kestrel-core

[![cargo-deny](https://github.com/WillCraig/kestrel-core/actions/workflows/deny.yml/badge.svg)](https://github.com/WillCraig/kestrel-core/actions/workflows/deny.yml)

The engine for **Kestrel**, an MIT-licensed code editor for iPad built for speed:
rope buffer, multi-cursor editing, tree-sitter syntax, LSP, git (gitoxide), fuzzy finder,
project search, Vim mode, and remote build/run/terminal through the `kestrel-remote` daemon.
Also: command palette and keymaps, settings, themes, tasks, terminal emulation, and the
C ABI (`kestrel-capi`) the Swift shell links against.

The iPad app shell lives in [WillCraig/kestrel](https://github.com/WillCraig/kestrel).

Status: working engine, not scaffold — 19 crates under `crates/` (~181k lines of Rust
in `crates/`), and `cargo test --workspace` passes 2,461 tests (5 ignored). Work is
tracked in issues, issue-first (see [CONTRIBUTING.md](CONTRIBUTING.md)).

Languages (`kestrel-syntax` registry): Swift, Rust, C++, C, Python, TypeScript, TSX
(TypeScript with JSX), and Java have tree-sitter grammars wired up. Blood is reserved
pending an upstream grammar (`GrammarStatus::AwaitingUpstream`) with fallback
highlighting only — see [docs/blood.md](docs/blood.md).

- [ARCHITECTURE.md](ARCHITECTURE.md) — goals, budgets, crate map, threading, FFI, remote protocol
- [CONTRIBUTING.md](CONTRIBUTING.md) — issue-first agent workflow and the pre-push gate
- [LICENSING.md](LICENSING.md) — MIT, and why no Zed code
- [docs/blood.md](docs/blood.md) — Blood support plan: what exists until its compiler ships
- [docs/vim-folds.md](docs/vim-folds.md) — Vim folds design (issue #741): editor-owned fold state, frame/shell contract
- [fuzz/README.md](fuzz/README.md) — cargo-fuzz setup for parsers of untrusted input

## Gate

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p kestrel-remote -- --version
```

Automatic CI is **paused as of 2026-12-17 per Will** because of GitHub-hosted
runner queues and pre-existing reds (#858, #859); all workflows are manual
`workflow_dispatch` only, with the original triggers preserved as comments under
`on:` for re-enabling later. The local gate on Delvargo — serialized under
`/tmp/kestrel-core-gate.lock` with `CARGO_INCREMENTAL=0`, plus the bench smoke
and daemon check — is the gate while paused; see
[CONTRIBUTING.md](CONTRIBUTING.md).

Fuzzing is separate from the workspace gate: `fuzz/` is a standalone cargo-fuzz crate
(empty `[workspace]` table in `fuzz/Cargo.toml`, nightly toolchain) with 53 `[[bin]]`
targets (52 files under `fuzz/fuzz_targets/` plus `keymap_json` under `fuzz/targets/`)
and 29 seed-corpus directories under `fuzz/corpus/`; see [fuzz/README.md](fuzz/README.md).

## Remote runner (Mac/Linux host)

Builds and terminals run on a host daemon restricted to your project roots. Build the
daemon (the “Mac/Linux runner runbook” in [ARCHITECTURE.md](ARCHITECTURE.md) covers
installing it at `~/.kestrel/bin/kestrel-remote` and version pairing), then launch the
installed daemon like:

```sh
cargo build --release -p kestrel-remote
~/.kestrel/bin/kestrel-remote --stdio --root ~/work/advent-of-code
```

The exact SSH launch line and `--root` semantics are in the runbook linked above.

License: MIT.
