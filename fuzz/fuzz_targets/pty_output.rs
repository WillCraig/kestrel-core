#![no_main]
//! Fuzz the daemon PTY output path (issue #48): arbitrary bytes a child
//! puts on its terminal — invalid UTF-8, split multi-byte characters,
//! escape sequences — through the incremental lossy decoder and the
//! frame batcher. The concatenation of decoded output must always equal
//! one-shot `String::from_utf8_lossy`, for any chunking the reader
//! thread's alignment produces. Also exercises size validation, whose
//! inputs arrive from the wire unchecked.

use kestrel_remote::pty::{validate_size, LossyUtf8Decoder, OutputBatcher};

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    // Derive the chunking and batch size from the input itself so one
    // corpus entry explores many alignments.
    let step = (data[0] as usize % 17) + 1;
    let batch_max = (data[1] as usize % 64) + 1;
    let payload = &data[2..];
    let expected = String::from_utf8_lossy(payload).into_owned();

    let mut decoder = LossyUtf8Decoder::new();
    let mut decoded = String::new();
    for chunk in payload.chunks(step) {
        decoded.push_str(&decoder.push(chunk));
    }
    decoded.push_str(&decoder.finish());
    assert_eq!(decoded, expected, "decoder diverged at step {step}");

    let mut batcher = OutputBatcher::new(batch_max);
    let mut batched = String::new();
    for chunk in payload.chunks(step) {
        if let Some(text) = batcher.push(chunk) {
            batched.push_str(&text);
        }
    }
    if let Some(text) = batcher.finish() {
        batched.push_str(&text);
    }
    assert_eq!(batched, expected, "batcher diverged at batch_max {batch_max}");

    // Wire-supplied dimensions: validation must never panic.
    let _ = validate_size(payload.first().copied().unwrap_or(0) as u16, step as u16);
});
