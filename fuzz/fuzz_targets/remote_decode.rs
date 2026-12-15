//! Fuzz target: feed arbitrary bytes to the kestrel-remote wire decoder
//! (`kestrel_remote_proto::decode`, 4-byte big-endian length + JSON), which
//! parses untrusted frames from the network-facing daemon and from the iPad
//! client.
//!
//! Two passes run over the same input: one decoding a stream of `Request`
//! frames (each decoded request is also handed to `kestrel_remote::handle`
//! and every response it produces must itself round-trip), and one decoding
//! a stream of `Response` frames.
//!
//! Invariants checked on every input:
//!
//! - The decoder never panics, whatever the length prefix claims
//!   (including values above `MAX_FRAME`).
//! - A successfully decoded message re-encodes and decodes to an equal
//!   message consuming exactly the encoded length.
//! - Decoding stops cleanly at the first incomplete (`Ok(None)`) or
//!   malformed (`Err`) frame; both are legal outcomes, not failures.
//!
//! Run with `cargo fuzz run remote_decode` from the repository root.

#![no_main]

use kestrel_remote::handle;
use kestrel_remote_proto::{decode, encode, Request, Response};
use libfuzzer_sys::fuzz_target;

/// Maximum frames decoded per pass of one input.
const MAX_FRAMES: usize = 16;

/// Decodes a stream of `T` frames from `data`, asserting the round-trip
/// invariant for each. `on_message` runs extra checks per decoded message
/// (used to exercise the daemon handler for requests).
fn check_stream<T>(data: &[u8], mut on_message: impl FnMut(&T))
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let mut rest = data;
    for _ in 0..MAX_FRAMES {
        match decode::<T>(rest) {
            Ok(Some((message, used))) => {
                assert!(used >= 4, "decoder consumed less than a length prefix");
                assert!(used <= rest.len(), "decoder consumed past the input");

                let framed = encode(&message);
                let (again, used_again) = decode::<T>(&framed)
                    .expect("re-encoded frame must decode")
                    .expect("re-encoded frame must be complete");
                assert_eq!(again, message);
                assert_eq!(used_again, framed.len());

                on_message(&message);
                rest = &rest[used..];
                if rest.is_empty() {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
}

fuzz_target!(|data: &[u8]| {
    // Requests, as received by the daemon; exercise the handler and check
    // that everything it emits is itself a well-formed response stream.
    check_stream::<Request>(data, |request| {
        for response in handle(request) {
            let framed = encode(&response);
            let (again, used) = decode::<Response>(&framed)
                .expect("handler response must decode")
                .expect("handler response must be complete");
            assert_eq!(again, response);
            assert_eq!(used, framed.len());
        }
    });

    // Responses, as received by the client.
    check_stream::<Response>(data, |_| {});
});
