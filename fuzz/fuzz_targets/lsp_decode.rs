//! Fuzz target: feed arbitrary bytes to the LSP `Content-Length` framing
//! decoder (`kestrel_lsp::decode_message`), which parses untrusted output
//! from a language server process.
//!
//! Invariants checked on every input:
//!
//! - The decoder never panics, whatever the header values claim (including
//!   content lengths near `usize::MAX`).
//! - A successfully decoded frame reports a consumed count within the input,
//!   and re-encoding its body with `encode_message` decodes back to exactly
//!   the same body, consuming the whole re-encoded frame.
//! - Decoding stops cleanly at the first incomplete frame (`Ok(None)`) or
//!   malformed frame (`Err`); both are legal outcomes, not failures.
//!
//! Run with `cargo fuzz run lsp_decode` from the repository root.

#![no_main]

use kestrel_lsp::{decode_message, encode_message, FrameError};
use libfuzzer_sys::fuzz_target;

/// Maximum frames decoded from one input, so a corpus entry made of many
/// tiny frames still terminates promptly.
const MAX_FRAMES: usize = 8;

fuzz_target!(|data: &[u8]| {
    let mut rest = data;
    for _ in 0..MAX_FRAMES {
        match decode_message(rest) {
            Ok(Some((body, used))) => {
                assert!(used > 0, "decoder consumed nothing");
                assert!(used <= rest.len(), "decoder consumed past the input");

                // Round-trip: our own encoder must produce a frame the
                // decoder reads back as the identical body.
                let framed = encode_message(&body);
                let (again, used_again) = decode_message(&framed)
                    .expect("re-encoded frame must decode")
                    .expect("re-encoded frame must be complete");
                assert_eq!(again, body);
                assert_eq!(used_again, framed.len());

                rest = &rest[used..];
                if rest.is_empty() {
                    break;
                }
            }
            // More bytes needed: a truncated final frame is expected.
            Ok(None) => break,
            // Malformed input is an expected outcome for a decoder; the
            // match must stay exhaustive over every error variant.
            Err(error) => match error {
                FrameError::MissingContentLength
                | FrameError::InvalidHeader
                | FrameError::InvalidUtf8
                | FrameError::HeaderTooLarge
                | FrameError::BodyTooLarge(_)
                | FrameError::DuplicateContentLength
                | FrameError::InvalidContentLength
                | FrameError::Truncated => break,
            },
        }
    }
});
