# kestrel-core

[![cargo-deny](https://github.com/WillCraig/kestrel-core/actions/workflows/deny.yml/badge.svg)](https://github.com/WillCraig/kestrel-core/actions/workflows/deny.yml)

The engine for **Kestrel**, an MIT-licensed code editor for iPad built for speed:
rope buffer, multi-cursor editing, tree-sitter syntax, LSP, git (gitoxide), fuzzy finder,
project search, Vim mode, and remote build/run/terminal through the `kestrel-remote` daemon.

The iPad app shell lives in [WillCraig/kestrel](https://github.com/WillCraig/kestrel).

Languages: Swift, Blood, Rust, C++, C, Python, TypeScript, Java.

- [ARCHITECTURE.md](ARCHITECTURE.md) — goals, budgets, crates, threading, FFI, remote protocol
- [CONTRIBUTING.md](CONTRIBUTING.md) — issue-first agent workflow
- [LICENSING.md](LICENSING.md) — MIT, and why no Zed code

```sh
cargo test --workspace
cargo run -p kestrel-remote -- --version
```

Status: scaffold. Work is tracked in issues by wave.

License: MIT.
