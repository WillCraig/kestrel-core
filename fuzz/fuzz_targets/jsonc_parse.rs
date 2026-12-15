//! Fuzz target: the JSONC parser consumes untrusted settings files.
//!
//! Invariant: arbitrary bytes must yield `Ok` or `Err`, never a panic,
//! and accepted values must convert to `serde_json` without panicking.
//!
//! Run: `cargo fuzz run jsonc_parse`

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(parsed) = kestrel_settings::jsonc::parse(text) {
        let _ = parsed.value.to_serde_value();
    }
});
