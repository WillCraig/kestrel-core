//! Fuzz target for the line-diff engine (`kestrel-git::diff`).
//!
//! The inputs are arbitrary file contents (untrusted: any repo blob or
//! pasted text can reach the gutter diff). The oracle is the engine's
//! core invariant: applying the returned hunks to the old lines must
//! reconstruct the new lines exactly, with hunks sorted and
//! non-overlapping. Any violation is a bug worth a minimized input.

#![no_main]

use kestrel_git::diff::{diff_texts, split_lines, EditWindow, Hunk, LineDiffer};
use libfuzzer_sys::fuzz_target;

fn assert_reconstructs(old: &[&str], new: &[&str], hunks: &[Hunk]) {
    let mut out: Vec<&str> = Vec::new();
    let (mut oi, mut ni) = (0usize, 0usize);
    for hunk in hunks {
        assert!(hunk.old_range.start >= oi && hunk.new_range.start >= ni);
        assert!(hunk.old_range.end <= old.len() && hunk.new_range.end <= new.len());
        assert!(hunk.old_range.start <= hunk.old_range.end);
        assert!(hunk.new_range.start <= hunk.new_range.end);
        let gap_old = &old[oi..hunk.old_range.start];
        let gap_new = &new[ni..hunk.new_range.start];
        assert_eq!(gap_old, gap_new);
        out.extend_from_slice(gap_old);
        out.extend_from_slice(&new[hunk.new_range.clone()]);
        oi = hunk.old_range.end;
        ni = hunk.new_range.end;
    }
    assert_eq!(&old[oi..], &new[ni..]);
    out.extend_from_slice(&old[oi..]);
    assert_eq!(out, new);
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    // Split the input into two texts at a char boundary.
    let mid = (text.len() / 2..=text.len())
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(text.len());
    let (old, new) = text.split_at(mid);

    let old_lines = split_lines(old);
    let new_lines = split_lines(new);

    // Full diff must reconstruct.
    let hunks = diff_texts(old, new);
    assert_reconstructs(&old_lines, &new_lines, &hunks);

    // Incremental path with a whole-file window must agree exactly.
    let mut differ = LineDiffer::new(old);
    let window = EditWindow::new(0..old_lines.len(), 0..new_lines.len());
    let via_window = differ.rediff(new, &window).to_vec();
    assert_eq!(via_window, hunks);

    // Sliced API must agree with the text API.
    assert_eq!(kestrel_git::diff::diff_lines(&old_lines, &new_lines), hunks);
});
