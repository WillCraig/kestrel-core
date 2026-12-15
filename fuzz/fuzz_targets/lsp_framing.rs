//! Fuzz target for the LSP framing decoder (untrusted server bytes).
//!
//! Invariant: arbitrary input never panics, never allocates beyond the
//! documented header/body caps, and any bodies it yields re-encode to a
//! stream that decodes to the same bodies. Any crash found by cargo-fuzz
//! becomes a regression test in `crates/lsp/src/transport.rs`.

#![no_main]

use kestrel_lsp::{decode_message, encode_bytes, FrameDecoder};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // One-shot decoder over the raw bytes.
    let _ = decode_message(data);

    // Streaming decoder fed in odd-sized chunks, as a socket would.
    let mut dec = FrameDecoder::new();
    let mut bodies: Vec<Vec<u8>> = Vec::new();
    for chunk in data.chunks(13) {
        match dec.feed(chunk) {
            Ok(frames) => bodies.extend(frames),
            Err(_) => break,
        }
    }
    let _ = dec.finish();

    // Round-trip: re-encoding decoded bodies must decode identically.
    if !bodies.is_empty() {
        let mut reframed = Vec::new();
        for body in &bodies {
            reframed.extend_from_slice(&encode_bytes(body));
        }
        let mut dec2 = FrameDecoder::new();
        if let Ok(again) = dec2.feed(&reframed) {
            assert_eq!(again, bodies, "frame round-trip mismatch");
        }
    }

    // JSON classification path: parse anything that looks JSON-ish and
    // feed it through serde_json (the reader's first step). Must not panic.
    if data.first() == Some(&b'{') {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) {
            let _ = value.to_string();
        }
    }
});
