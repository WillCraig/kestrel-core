//! Fuzz target for multi-cursor edit transactions (`kestrel-editor`).
//!
//! A derived sequence of insert / paste / backspace / delete-forward /
//! newline operations is applied at derived multi-selections. The core
//! invariant under test needs no second model of the semantics: every
//! successful transaction's inverse must restore the exact pre-edit text
//! on a clone, and re-applying must reproduce the post-edit text. Every
//! tenth operation deliberately uses an out-of-bounds selection, which
//! must fail with the buffer (text and version) untouched — validation
//! happens before any edit by contract.
//!
//! Run: `cargo fuzz run editor_edits` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_editor::{
    backspace, delete_forward, insert_newline, insert_text, paste, Buffer, EditOutcome, Selection,
    SelectionSet,
};
use libfuzzer_sys::fuzz_target;

const MAX_CHARS: usize = 512;

fn byte_at(data: &[u8], i: usize) -> usize {
    usize::from(data[i % data.len()])
}

fn selections_for(data: &[u8], len: usize, step: usize, out_of_bounds: bool) -> SelectionSet {
    let count = 1 + byte_at(data, step * 13 + 1) % 3;
    let mut set = SelectionSet::default();
    for i in 0..count {
        let base = step * 31 + i * 7;
        let mut lo = if len == 0 { 0 } else { byte_at(data, base) % (len + 1) };
        let mut hi = if len == 0 { 0 } else { byte_at(data, base + 2) % (len + 1) };
        if hi < lo {
            std::mem::swap(&mut lo, &mut hi);
        }
        if out_of_bounds && i == 0 {
            hi = len + 1 + byte_at(data, base + 4) % 16;
        }
        // Alternate head/anchor direction: selections may be backwards.
        if byte_at(data, base + 6) % 2 == 0 {
            set.add(Selection { anchor: lo, head: hi });
        } else {
            set.add(Selection { anchor: hi, head: lo });
        }
    }
    set
}

fn check_outcome(before_text: &str, after: &Buffer, outcome: &EditOutcome) {
    let after_text = after.text();
    for sel in outcome.selections.as_slice() {
        assert!(sel.anchor <= after.len_chars(), "outcome cursor in bounds");
        assert!(sel.head <= after.len_chars(), "outcome cursor in bounds");
    }
    let mut restored = after.clone();
    outcome.transaction.apply_inverse(&mut restored);
    assert_eq!(restored.text(), before_text, "inverse restores pre-edit text");
    outcome.transaction.apply(&mut restored);
    assert_eq!(restored.text(), after_text, "re-apply reproduces post-edit text");
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 16 {
        return;
    }
    let initial: String = String::from_utf8_lossy(&data[8..])
        .chars()
        .take(MAX_CHARS)
        .collect();
    let snippet: String = String::from_utf8_lossy(&data[8..])
        .chars()
        .skip(2)
        .take(4)
        .collect();
    let mut buf = Buffer::from_text(&initial);

    for step in 0..12 {
        let before_text = buf.text();
        let before_version = buf.version();
        let out_of_bounds = step % 10 == 9;
        let sels = selections_for(data, buf.len_chars(), step, out_of_bounds);
        let op = byte_at(data, step * 17 + 3) % 5;
        let result = match op {
            0 => insert_text(&mut buf, &sels, &snippet),
            1 => paste(&mut buf, &sels, &snippet),
            2 => backspace(&mut buf, &sels),
            3 => delete_forward(&mut buf, &sels),
            _ => insert_newline(&mut buf, &sels),
        };
        match result {
            Ok(outcome) => {
                assert!(!out_of_bounds, "out-of-bounds selection must be rejected");
                check_outcome(&before_text, &buf, &outcome);
            }
            Err(_) => {
                assert_eq!(buf.text(), before_text, "failed op leaves text untouched");
                assert_eq!(buf.version(), before_version, "failed op leaves version untouched");
            }
        }
    }
});
