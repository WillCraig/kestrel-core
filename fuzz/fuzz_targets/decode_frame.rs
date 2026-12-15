#![no_main]

//! Fuzz target for the display-list decoder (issue #25): arbitrary bytes
//! must decode or error, never panic or force a huge allocation.
//! Run: `cargo fuzz run decode_frame` (requires nightly + cargo-fuzz).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(frame) = kestrel_render::encode::decode(data) {
        // Anything accepted must re-encode and re-decode identically.
        let blob = kestrel_render::encode::encode(&frame).expect("decoded frame encodes");
        assert_eq!(blob.as_slice(), data);
    }
});
