//! Fuzz target for the crash-recovery entry parser
//! (`kestrel_project::recovery::parse_recovery_file`, issue #451).
//!
//! Recovery files are re-read from the app's support directory on
//! every launch; a torn or tampered snapshot must never panic the
//! recovery scan or restore the wrong buffer. The parser must be
//! total, and any successful parse must be internally consistent.
//! Run with: `cargo fuzz run recovery_parse` (requires a nightly
//! toolchain and cargo-fuzz).

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(parsed) = kestrel_project::recovery::parse_recovery_file(data) {
        assert_eq!(
            parsed.entry.payload_len as usize,
            data.len() - parsed.payload_offset,
            "payload_len must land exactly on the remaining bytes"
        );
        assert_eq!(
            parsed.entry.id.len(),
            16,
            "minted ids are 16 hex digits: {}",
            parsed.entry.id
        );
        assert!(
            data[..parsed.payload_offset].ends_with(b"\n"),
            "payload starts after the header newline"
        );
    }
});
