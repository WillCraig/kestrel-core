//! Fuzz target for the C ABI's untrusted-input boundary (#28).
//!
//! The Swift shell passes NUL-terminated strings and char indices across;
//! `fuzz_dispatch` feeds arbitrary bytes through the exact validation and
//! out-string paths the exports use and asserts their invariants (errors
//! never mutate the buffer, success inserts precisely, out-strings
//! round-trip, nothing panics).
//!
//! Run with: `cargo +nightly fuzz run capi_insert` from the repo root
//! (cargo-fuzz: https://github.com/rust-fuzz/cargo-fuzz). Not run in CI:
//! fuzzing needs nightly sanitizer support; CI covers the same logic with
//! the proptest invariants in crates/capi.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    kestrel_capi::fuzz_dispatch(data);
});
