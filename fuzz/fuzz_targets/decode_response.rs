#![no_main]
//! Fuzz the response-side decode boundary: a single frame, garbage bytes,
//! and a stream of concatenated frames (as a streaming reader walks them).

use kestrel_remote_proto::{decode, Request, Response};

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let _ = decode::<Response>(data);
    let _ = decode::<Request>(data);

    let mut rest = data;
    while let Ok(Some((_, used))) = decode::<Response>(rest) {
        if used == 0 || used > rest.len() {
            break;
        }
        rest = &rest[used..];
    }
});
