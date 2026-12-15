//! Fuzz target for the terminal output buffer (`kestrel-terminal`).
//!
//! Streamed remote output is untrusted and arbitrarily chunked (PTY
//! packet boundaries split mid-line and mid-escape). Feeding derived
//! chunks must keep the scrollback invariants: at most `max_lines`
//! completed lines, no newlines inside stored lines or the partial
//! line, empty pushes are no-ops, and pushes without newlines append
//! verbatim to the partial line.
//!
//! Run: `cargo fuzz run terminal_output` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_terminal::OutputBuffer;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    let text: String = String::from_utf8_lossy(&data[2..])
        .chars()
        .take(4096)
        .collect();
    let cap = usize::from(data[0]) % 8;
    let chunk_size = usize::from(data[1]) % 9;
    let mut buf = OutputBuffer::new(cap);
    let effective_cap = cap.max(1);

    // Empty push is a no-op.
    let before_lines: Vec<String> = buf.lines().map(str::to_owned).collect();
    buf.push("");
    assert_eq!(
        buf.lines().map(str::to_owned).collect::<Vec<_>>(),
        before_lines
    );
    assert_eq!(buf.partial(), "");

    if chunk_size == 0 {
        buf.push(&text);
    } else {
        for chunk in text.as_bytes().chunks(chunk_size) {
            // Chunks may split UTF-8; a real streamer hands us &str
            // chunks, so lossy-convert per chunk (also exercises
            // replacement-char handling).
            buf.push(&String::from_utf8_lossy(chunk));
            assert!(buf.lines().count() <= effective_cap, "scrollback cap");
        }
    }
    assert!(buf.lines().count() <= effective_cap, "scrollback cap");
    for line in buf.lines() {
        assert!(!line.contains('\n'), "stored lines have no newline");
    }
    assert!(!buf.partial().contains('\n'), "partial line has no newline");

    // No-newline pushes append verbatim to the partial line.
    let mut plain = OutputBuffer::new(cap);
    plain.push("ab");
    plain.push("cd");
    assert_eq!(plain.partial(), "abcd");
    assert_eq!(plain.lines().count(), 0);
    plain.push("\n");
    assert_eq!(plain.partial(), "");
    assert_eq!(plain.lines().collect::<Vec<_>>(), vec!["abcd"]);
});
