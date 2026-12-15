//! Fuzz target: apply a derived sequence of edits to `kestrel_buffer::Buffer`
//! and to a plain `Vec<char>` model in lockstep; the two must agree exactly
//! after every single edit (text, line count, every line, edit version).
//!
//! Input format (all derived from the raw bytes, so libFuzzer's mutations
//! stay meaningful):
//!
//! - The bytes before the first `\n` are the initial buffer contents
//!   (invalid UTF-8 is lossily replaced, which also exercises multi-byte and
//!   replacement-char handling). With no `\n`, the whole input is initial
//!   text and no edits are applied.
//! - The remaining bytes are 3-byte edit records `[tag, x, y]`:
//!   - `tag % 4 == 0`: insert at char `x % (len + 1)` one of a fixed pool of
//!     strings (plain text, newlines, Unicode, whitespace, and empty).
//!   - `tag % 4 == 1`: delete the range starting at `x % len` of length
//!     `y % (len - start + 1)` (skipped when the buffer is empty).
//!   - `tag % 4 == 2`: replace that range with a pool string.
//!   - `tag % 4 == 3`: delete everything, then insert a pool string.
//!
//! Coordinates are reduced modulo the current length on purpose:
//! `Buffer::insert`/`delete` document a panic on out-of-bounds indices, so
//! out-of-bounds is a caller bug, not something this target may feed. Any
//! panic here, or any divergence from the model, is a real bug in the rope.
//!
//! Work per input is bounded (at most 128 edits, at most 4096 chars) so a
//! single corpus entry always finishes quickly.

#![no_main]

use kestrel_buffer::Buffer;
use libfuzzer_sys::fuzz_target;

/// Strings inserted by fuzz edits, chosen by `y`. Listed from most mundane
/// to most hostile: empty, indentation, line breaks of every flavour the
/// rope recognizes (see `model_lines`), non-ASCII, astral pair.
const INSERTS: [&str; 9] = [
    "",
    "x",
    "hello",
    "  indented\t",
    "\n",
    "a\nb\n",
    "a\r\nb",
    "\u{b}\u{2029}",
    "λé🦀",
];

const MAX_OPS: usize = 128;
const MAX_CHARS: usize = 4096;

/// Whether `ch` ends a line on its own. `\r` is handled separately because
/// a CRLF pair is a single line break.
fn is_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// The model's lines, following ropey's (default `unicode_lines`) line
/// indexing: a line ends after LF, CRLF, CR, VT, FF, NEL, LS or PS, and a
/// final segment (possibly empty) always exists. This exact set matters —
/// an earlier version of this target only split on `\n` and "crashed" on
/// the first vertical tab libFuzzer fed it (kept as corpus seed-007).
fn model_lines(model: &[char]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = model.iter().peekable();
    while let Some(&ch) = chars.next() {
        current.push(ch);
        if ch == '\r' {
            if chars.peek() == Some(&&'\n') {
                current.push(chars.next().copied().unwrap_or_default());
            }
            lines.push(std::mem::take(&mut current));
        } else if is_line_break(ch) {
            lines.push(std::mem::take(&mut current));
        }
    }
    lines.push(current);
    lines
}

fn check(buffer: &Buffer, model: &[char], expected_version: u64) {
    let expected_text: String = model.iter().collect();
    assert_eq!(buffer.text(), expected_text);
    assert_eq!(buffer.len_chars(), model.len());
    assert_eq!(buffer.version(), expected_version);

    let lines = model_lines(model);
    assert_eq!(buffer.line_count(), lines.len());
    for (idx, expected) in lines.iter().enumerate() {
        assert_eq!(&buffer.line(idx), expected, "line {idx} diverged");
    }
    assert_eq!(buffer.is_empty(), model.is_empty());
}

/// A delete range derived from `x`/`y`, always in bounds for a non-empty
/// model. May be empty (`end == start`), which the rope must tolerate.
fn delete_range(model_len: usize, x: u8, y: u8) -> std::ops::Range<usize> {
    debug_assert!(model_len > 0);
    let start = usize::from(x) % model_len;
    let max_len = model_len - start;
    let len = usize::from(y) % (max_len + 1);
    start..start + len
}

fn apply_insert(
    buffer: &mut Buffer,
    model: &mut Vec<char>,
    version: &mut u64,
    char_idx: usize,
    text: &str,
) {
    debug_assert!(char_idx <= model.len());
    buffer.insert(char_idx, text);
    *version += 1;
    for (offset, ch) in text.chars().enumerate() {
        model.insert(char_idx + offset, ch);
    }
}

fn apply_delete(
    buffer: &mut Buffer,
    model: &mut Vec<char>,
    version: &mut u64,
    range: std::ops::Range<usize>,
) {
    debug_assert!(range.end <= model.len());
    buffer.delete(range.clone());
    *version += 1;
    model.drain(range);
}

fuzz_target!(|data: &[u8]| {
    let (initial, mut ops): (&[u8], &[u8]) = match data.iter().position(|&b| b == b'\n') {
        Some(newline) => (&data[..newline], &data[newline + 1..]),
        None => (data, &[]),
    };
    let initial_text: String = String::from_utf8_lossy(initial)
        .chars()
        .take(MAX_CHARS)
        .collect();

    let mut buffer = Buffer::from_text(&initial_text);
    let mut model: Vec<char> = initial_text.chars().collect();
    let mut version: u64 = 0;
    check(&buffer, &model, version);

    for _ in 0..MAX_OPS {
        if ops.len() < 3 {
            break;
        }
        let (tag, x, y) = (ops[0], ops[1], ops[2]);
        ops = &ops[3..];
        let insert_text = INSERTS[usize::from(y) % INSERTS.len()];

        match tag % 4 {
            0 => {
                if model.len() + insert_text.chars().count() > MAX_CHARS {
                    continue;
                }
                let pos = usize::from(x) % (model.len() + 1);
                apply_insert(&mut buffer, &mut model, &mut version, pos, insert_text);
            }
            1 => {
                if model.is_empty() {
                    continue;
                }
                let range = delete_range(model.len(), x, y);
                apply_delete(&mut buffer, &mut model, &mut version, range);
            }
            2 => {
                if model.is_empty() {
                    if insert_text.chars().count() <= MAX_CHARS {
                        apply_insert(&mut buffer, &mut model, &mut version, 0, insert_text);
                    }
                } else {
                    let range = delete_range(model.len(), x, y);
                    let new_len = model.len() - range.len() + insert_text.chars().count();
                    if new_len > MAX_CHARS {
                        continue;
                    }
                    let start = range.start;
                    apply_delete(&mut buffer, &mut model, &mut version, range);
                    apply_insert(&mut buffer, &mut model, &mut version, start, insert_text);
                }
            }
            _ => {
                // tag % 4 == 3: clear, then insert.
                if insert_text.chars().count() > MAX_CHARS {
                    continue;
                }
                if !model.is_empty() {
                    let range = 0..model.len();
                    apply_delete(&mut buffer, &mut model, &mut version, range);
                }
                apply_insert(&mut buffer, &mut model, &mut version, 0, insert_text);
            }
        }
        check(&buffer, &model, version);
    }
});
