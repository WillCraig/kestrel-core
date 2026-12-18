#![no_main]

//! Fuzz target: arbitrary child stdout/stderr bytes through the daemon's
//! incremental UTF-8 output decoder.
//!
//! Invariant (also covered by a tear-pbt property in `kestrel-remote`): decoding in
//! 7-byte chunks — which splits multi-byte characters at arbitrary points,
//! as pipe reads do — yields exactly `String::from_utf8_lossy(input)`, and
//! never panics. A malicious or buggy build script must not be able to
//! crash the daemon with its output.

use kestrel_remote::exec::LossyUtf8Decoder;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let expected = String::from_utf8_lossy(data).into_owned();
    let mut decoder = LossyUtf8Decoder::new();
    let mut got = String::new();
    for chunk in data.chunks(7) {
        got.push_str(&decoder.push(chunk));
    }
    got.push_str(&decoder.finish());
    assert_eq!(got, expected);
});
