//! Fuzz hex-color parsing/formatting: arbitrary strings must never panic,
//! and anything that parses must round-trip through `to_hex`.
//!
//! Run: `cargo fuzz run parse_hex` (nightly, from the repo root).

#![no_main]

use kestrel_theme::{parse_hex, Rgba};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Some(color) = parse_hex(&text) {
        assert_eq!(Rgba::parse(&color.to_hex()), Some(color));
        let _ = color.contrast_ratio(Rgba::rgb(0, 0, 0));
        let _ = color.luminance();
    }
});
