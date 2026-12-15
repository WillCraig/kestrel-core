//! Fuzz target for the untrusted-input surface of `kestrel-git`.
//!
//! A git repository directory is attacker-controlled input to a code
//! editor (cloning/opening an untrusted repo must never crash the host
//! app). This target feeds arbitrary bytes into every public entry point
//! that parses on-disk or string input:
//!
//! * `transport_for_url` / `gutter_for_hunk` over arbitrary strings/counts
//! * `Repository::open` + `status` + `ahead_behind` + `branch_name` over
//!   a directory whose `.git/HEAD` and `.git/config` are the fuzzer bytes
//!
//! The contract is simply: never panic, whatever the input. Errors are
//! expected and ignored. Run with `cargo fuzz run status-open` from the
//! `fuzz/` directory (requires nightly; see CONTRIBUTING.md rule 10).

#![no_main]

use libfuzzer_sys::fuzz_target;
use std::path::PathBuf;

fuzz_target!(|data: &[u8]| {
    // Pure helpers over arbitrary input.
    let text = String::from_utf8_lossy(data);
    let _ = kestrel_git::transport_for_url(&text);
    let byte = |i: usize| u32::from(*data.get(i).unwrap_or(&0));
    let _ = kestrel_git::gutter_for_hunk(byte(0), byte(1));

    // A would-be repository whose most-parsed files are the fuzz bytes.
    let dir: PathBuf =
        std::env::temp_dir().join(format!("kestrel-fuzz-{}", std::process::id()));
    let git_dir = dir.join(".git");
    let _ = std::fs::create_dir_all(&git_dir);
    let _ = std::fs::write(git_dir.join("HEAD"), data);
    let _ = std::fs::write(git_dir.join("config"), data);
    if let Ok(repo) = kestrel_git::Repository::open(&dir) {
        let _ = repo.status();
        let _ = repo.ahead_behind();
        let _ = repo.branch_name();
        let _ = repo.head_oid();
    }
    let _ = std::fs::remove_dir_all(&dir);
});
