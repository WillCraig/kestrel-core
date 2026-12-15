# Fuzzing

cargo-fuzz (libFuzzer) targets for every Kestrel parser of untrusted input
and for the rope's edit operations, per the testing strategy in
ARCHITECTURE.md and rule 10 in CONTRIBUTING.md.

This crate is deliberately **excluded from the workspace** (see the empty
`[workspace]` table in `Cargo.toml`): fuzz targets need a nightly compiler
and sanitizer flags, and must not slow down or break the normal
`cargo test --workspace` / clippy CI. Each target is an independent `[[bin]]`
in `fuzz_targets/` with its own seed corpus in `corpus/<target>/`, so new
targets can be added without touching existing ones.

## Targets

| Target | Surface | Invariants |
|---|---|---|
| `rope_edits` | `kestrel-buffer` insert/delete/replace | Buffer matches a `Vec<char>` model after every edit: full text, char count, line count, every line, edit version |
| `lsp_decode` | `kestrel-lsp::decode_message` (language-server output) | Never panics on any bytes; decoded frames re-encode and round-trip; consumed counts stay in bounds |
| `remote_decode` | `kestrel-remote-proto::decode` for `Request` and `Response` (wire frames from the network), plus `kestrel-remote::handle` | Never panics on any length prefix or JSON; decoded messages round-trip; handler responses are well-formed frames |

Each target's input format is documented at the top of its source file.
Targets decode the raw bytes themselves (no `arbitrary` derive), keeping
this crate's dependency surface to `libfuzzer-sys` plus the crates under
test (and `serde` traits for the shared round-trip helper in
`remote_decode`).

## Running

Requires a nightly Rust toolchain and a C++ compiler (for libFuzzer):

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
sudo apt-get install clang   # Debian/Ubuntu; macOS ships clang via Xcode CLT

cargo fuzz list                              # all targets
cargo fuzz run rope_edits                    # fuzz until Ctrl-C
cargo fuzz run lsp_decode -- -max_total_time=60
cargo fuzz build remote_decode               # just build the target
```

The checked-in seeds in `corpus/<target>/` are replayed first on every run,
so keeping them valid is part of keeping the targets green.

## Weekly CI

`.github/workflows/fuzz.yml` runs on a weekly schedule (and on manual
dispatch) on `ubuntu-latest`: it installs nightly + cargo-fuzz, then runs
**every** target found in `fuzz/fuzz_targets/` for 5 minutes each
(`-max_total_time=300`). Adding a target file is enough to include it;
there is no list to update. On failure the crash artifacts from
`fuzz/artifacts/` are uploaded to the workflow run.

## When a crash is found

1. Reproduce it: `cargo fuzz run <target> fuzz/artifacts/<target>/crash-<hash>`
   (or minimize with `cargo fuzz tmin <target> <crash-file>`).
2. Fix the bug in the owning crate — a panic in a target is always a bug in
   the code under test, never something to mask inside the target.
3. Turn the crash input into a permanent regression test: a unit test in
   the owning crate using the (minimized) bytes, and keep the input as a
   seed in `corpus/<target>/` so future runs replay it first.
4. Mention the crash and the regression test in the PR that fixes it.
