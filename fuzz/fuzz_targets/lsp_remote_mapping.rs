//! Fuzz target for remote-LSP URI mapping and outbound UTF-8 chunking
//! (untrusted server bytes and client payloads).
//!
//! Invariants: arbitrary input never panics; mapping JSON through
//! either direction twice is a fixed point after the first pass (the
//! second pass must find nothing left to rewrite); the chunk encoder's
//! output equals one-shot `from_utf8_lossy` of the whole input. Any
//! crash found by cargo-fuzz becomes a regression test in
//! `crates/lsp/src/remote.rs`.

#![no_main]

use kestrel_lsp::remote::{UriMapping, Utf8ChunkEncoder};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mapping = UriMapping::new("file:///client/ws", "/remote/ws");

    // JSON mapping over anything that parses; the encoder over raw
    // bytes in odd chunks, as the transport would receive them.
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
            let once = mapping.map_client_to_remote_json(&value);
            assert_eq!(once, mapping.map_client_to_remote_json(&once));
            let once_in = mapping.map_remote_to_client_json(&value);
            assert_eq!(once_in, mapping.map_remote_to_client_json(&once_in));
        }
    }

    let mut encoder = Utf8ChunkEncoder::new();
    let mut out = String::new();
    for chunk in data.chunks(7) {
        out.push_str(&encoder.push(chunk));
    }
    out.push_str(&encoder.finish());
    assert_eq!(out, String::from_utf8_lossy(data).into_owned());

    // Bare string mapping / URI conversion on arbitrary text.
    let text = String::from_utf8_lossy(data);
    let _ = mapping.to_remote_uri(&text);
    let _ = mapping.to_client_uri(&text);
    let _ = kestrel_lsp::remote::file_uri_to_path(&text);
    let _ = kestrel_lsp::remote::path_to_file_uri(&text);
});
