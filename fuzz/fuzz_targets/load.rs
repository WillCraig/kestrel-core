//! Fuzz target for the streaming buffer loader (`Buffer::load`).
//!
//! The loader parses untrusted file bytes (UTF-8/UTF-16 detection, lossy
//! decoding, line-ending scanning), so it must never panic. Run with:
//! `cargo fuzz run load` (requires a nightly toolchain and cargo-fuzz).

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(buffer) = kestrel_buffer::Buffer::load(data) {
        // Exercise the save path and detection helpers on whatever the
        // loader produced; all of this must stay panic-free.
        let _ = buffer.to_bytes();
        let _ = buffer.text();
        let _ = buffer.line_ending();
        let _ = buffer.feature_policy();
    }
    let _ = kestrel_buffer::detect_encoding(data);
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = kestrel_buffer::detect_line_endings(text);
    }
});
