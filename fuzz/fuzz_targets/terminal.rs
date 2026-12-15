#![no_main]
//! Fuzz the VT parser with arbitrary streamed output.
//!
//! Invariants checked on every input (any violation is a bug, and every
//! crash found by cargo-fuzz becomes a regression test in
//! `crates/terminal/src/vt.rs`):
//! - the viewport always has `rows` rows of `cols` cells,
//! - the cursor stays inside the viewport,
//! - scrollback never exceeds its cap,
//! - link detection over every retained row never panics.
//!
//! Seed corpus lives in `fuzz/corpus/terminal/`; run a bounded pass with
//! `cargo +nightly fuzz run terminal fuzz/corpus/terminal -- -max_total_time=120`.

use kestrel_terminal::grid::{detect_links_in_text, Grid};
use kestrel_terminal::Terminal;
use libfuzzer_sys::fuzz_target;

fn check_grid(grid: &Grid, cap: usize) {
    assert!(grid.cols() >= 1);
    assert!(grid.rows() >= 1);
    assert!(grid.cursor().col < grid.cols(), "cursor col out of bounds");
    assert!(grid.cursor().row < grid.rows(), "cursor row out of bounds");
    assert!(
        grid.scrollback_len() <= cap,
        "scrollback {} exceeds cap {}",
        grid.scrollback_len(),
        cap
    );
    for r in 0..grid.rows() {
        let row = grid.screen_row(r).expect("screen row exists");
        assert_eq!(row.cells().len(), grid.cols());
        let _ = row.text();
        let _ = grid.screen_row_links(r);
    }
    for i in 0..grid.scrollback_len() {
        let row = grid.scrollback_row(i).expect("scrollback row exists");
        assert_eq!(row.cells().len(), grid.cols());
        let _ = grid.scrollback_row_links(i);
    }
    let _ = grid.to_plain_text();
    let _ = grid.all_links();
}

fuzz_target!(|data: &[u8]| {
    // Derive dimensions deterministically from the first input bytes so
    // resize paths are fuzzed too. Empty/tiny inputs still exercise the
    // parser at the default size.
    let mut dims = [80usize, 24usize];
    if data.len() >= 2 {
        dims[0] = (data[0] as usize % 40) + 1;
        dims[1] = (data[1] as usize % 12) + 1;
    }
    let cap = 64usize;
    let mut t = Terminal::with_scrollback(dims[0], dims[1], cap);
    // Feed in two chunks at an arbitrary split to fuzz parser state
    // carry-over (mid-escape and mid-UTF-8 splits included).
    let split = if data.len() > 2 {
        (data[2] as usize) % (data.len() + 1)
    } else {
        data.len()
    };
    t.feed(&data[..split]);
    check_grid(t.grid(), cap);
    t.feed(&data[split..]);
    check_grid(t.grid(), cap);
    // Always resize at least once when we have spare bytes for dims.
    if data.len() >= 5 {
        let cols = (data[3] as usize % 50) + 1;
        let rows = (data[4] as usize % 16) + 1;
        t.resize(cols, rows);
        check_grid(t.grid(), cap);
        t.grid_mut().reset();
        check_grid(t.grid(), cap);
        t.feed(data);
        check_grid(t.grid(), cap);
    }
    // The free-standing link scanner must also survive arbitrary text.
    if let Ok(s) = std::str::from_utf8(data) {
        for link in detect_links_in_text(s) {
            assert!(link.byte_start <= link.byte_end && link.byte_end <= s.len());
            assert!(s.is_char_boundary(link.byte_start));
            assert!(s.is_char_boundary(link.byte_end));
        }
    }
});
