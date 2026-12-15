//! Fuzzes the daemon frame decoder with arbitrary bytes.
//!
//! The bytes are treated as if they arrived over the SSH channel from the
//! remote daemon — i.e. fully untrusted. The decoder must never panic;
//! malformed frames surface as `Err`, partial frames as `Ok(None)`, and a
//! stream that errors keeps erroring (no resynchronisation attempt).
//!
//! Run: `cargo fuzz run frame_stream`

#![no_main]

use kestrel_remote::client::FrameStream;
use kestrel_remote_proto::{Request, Response};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut stream = FrameStream::new();
    // Feed in odd-sized chunks, mirroring SSH packet boundaries.
    let mut rest = data;
    while !rest.is_empty() {
        let n = rest.len().min(13);
        stream.push(&rest[..n]);
        rest = &rest[n..];
        // Drain whatever decoded; on a protocol error the correct
        // behaviour is to keep returning Err (handled by failing fast in
        // this harness — panics are what we are hunting for).
        for _ in 0..4 {
            match stream.next_message::<Response>() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => break,
            }
        }
    }
    let _ = stream.next_message::<Request>();
    let _ = stream.next_message::<Response>();

    // Also try the whole input as one push.
    let mut whole = FrameStream::new();
    whole.push(data);
    let _ = whole.next_message::<Response>();
});
