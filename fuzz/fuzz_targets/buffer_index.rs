//! Fuzz target for `kestrel-buffer` offset conversions and anchors.
//!
//! Input layout: the first bytes select probe offsets and drive a short
//! derived edit sequence; the rest is lossily-decoded initial text (capped,
//! so exhaustive round-trip checks stay cheap). Every conversion in
//! [`kestrel_buffer::Buffer`] is documented total — out-of-range offsets
//! clamp, mid-char offsets snap down — so arbitrary probes must never
//! panic and valid offsets must round-trip exactly. Anchors created
//! before a derived edit sequence (including a log prune) must always
//! resolve inside the buffer.
//!
//! Run: `cargo fuzz run buffer_index` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_buffer::{Bias, Buffer, Point};
use libfuzzer_sys::fuzz_target;

const MAX_CHARS: usize = 2048;
const EXHAUSTIVE_CHARS: usize = 256;

fn text_from(data: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(data);
    lossy.chars().take(MAX_CHARS).collect()
}

fn pick(data: &[u8], offset: usize, modulus: usize) -> usize {
    if modulus == 0 || data.is_empty() {
        return 0;
    }
    usize::from(data[offset % data.len()]) % modulus
}

fn check_buffer(buf: &Buffer, data: &[u8]) {
    let len_chars = buf.len_chars();
    let len_bytes = buf.len_bytes();
    let len_utf16 = buf.len_utf16();

    if len_chars <= EXHAUSTIVE_CHARS {
        let mut prev_byte = 0;
        let mut prev_utf16 = 0;
        let mut prev_point = Point::new(0, 0);
        for c in 0..=len_chars {
            let byte = buf.char_to_byte(c);
            let utf16 = buf.char_to_utf16(c);
            let point = buf.char_to_point(c);
            assert!(byte >= prev_byte && utf16 >= prev_utf16 && point >= prev_point);
            prev_byte = byte;
            prev_utf16 = utf16;
            prev_point = point;
            assert_eq!(buf.byte_to_char(byte), c, "char->byte->char at {c}");
            assert_eq!(buf.utf16_to_char(utf16), c, "char->utf16->char at {c}");
            assert_eq!(buf.point_to_char(point), c, "char->point->char at {c}");
            assert_eq!(buf.byte_to_utf16(byte), utf16, "byte->utf16 at {c}");
            assert_eq!(buf.utf16_to_byte(utf16), byte, "utf16->byte at {c}");
            assert_eq!(buf.point_to_byte(point), byte, "point->byte at {c}");
            assert_eq!(buf.point_to_utf16(point), utf16, "point->utf16 at {c}");
            assert_eq!(buf.clamp_point(point), point, "point at {c} is clamped");
            assert!(buf.line_of_char(c) < buf.line_count());
        }
        assert_eq!(prev_byte, len_bytes);
        assert_eq!(prev_utf16, len_utf16);
    }

    // Lines tile the whole buffer contiguously.
    let mut expect_start = 0;
    for line in 0..buf.line_count() {
        let range = buf.line_range_char(line);
        assert_eq!(range.start, expect_start, "line {line} starts contiguously");
        assert_eq!(range.start, buf.line_start_char(line));
        assert!(range.start <= range.end && range.end <= len_chars);
        expect_start = range.end;
        assert!(buf.line_start_byte(line) <= len_bytes);
        assert!(buf.line_start_utf16(line) <= len_utf16);
    }
    assert_eq!(expect_start, len_chars, "lines cover the buffer");

    // Arbitrary probes, including absurd magnitudes: totality + ranges.
    for slot in 0..8 {
        let raw = data
            .get(slot)
            .map_or(0, |b| usize::from(*b).wrapping_mul(0x0101_0101));
        for probe in [raw, raw % 97, usize::MAX - slot, slot] {
            assert!(buf.clamp_char_offset(probe) <= len_chars);
            assert!(buf.clamp_byte_offset(probe) <= len_bytes);
            assert!(buf.clamp_utf16_offset(probe) <= len_utf16);
            assert!(buf.char_to_byte(probe) <= len_bytes);
            assert!(buf.byte_to_char(probe) <= len_chars);
            assert!(buf.char_to_utf16(probe) <= len_utf16);
            assert!(buf.utf16_to_char(probe) <= len_chars);
            assert!(buf.byte_to_utf16(probe) <= len_utf16);
            assert!(buf.utf16_to_byte(probe) <= len_bytes);
            let point = buf.char_to_point(probe);
            assert!(point.line < buf.line_count());
            assert!(buf.point_to_char(point) <= len_chars);
            assert!(buf.point_to_byte(point) <= len_bytes);
            assert!(buf.point_to_utf16(point) <= len_utf16);
            let clamped = buf.clamp_point(Point::new(probe, probe));
            assert!(clamped.line < buf.line_count());
            assert!(buf.point_to_char(clamped) <= len_chars);
            assert!(buf.line_start_char(probe) <= len_chars);
            assert!(buf.line_of_char(buf.clamp_char_offset(probe)) < buf.line_count());
        }
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 8 {
        return;
    }
    let initial = text_from(&data[8..]);
    let mut buf = Buffer::from_text(&initial);

    // Anchors at derived offsets, both biases.
    let mut anchors = Vec::new();
    for i in 0..4 {
        let at = pick(data, i * 2, buf.len_chars() + 3);
        anchors.push(buf.anchor_at(at, if i % 2 == 0 { Bias::Left } else { Bias::Right }));
    }

    check_buffer(&buf, data);

    // Derived edit sequence with in-range coordinates (Buffer::insert /
    // delete document panics out of range; the editor layer is what
    // validates user selections — see the editor_edits target).
    for step in 0..8 {
        let len = buf.len_chars();
        match data[step % data.len()].wrapping_add(u8::try_from(step).unwrap_or(0)) % 3 {
            0 => {
                let at = pick(data, step * 3 + 1, len + 1);
                let snippet: String = initial.chars().take(3).collect();
                buf.insert(at, &snippet);
            }
            1 if len > 0 => {
                let start = pick(data, step * 5 + 2, len);
                let count = pick(data, step * 7 + 3, 4).min(len - start);
                buf.delete(start..start + count);
            }
            _ => {
                let at = pick(data, step * 11 + 4, len + 1);
                buf.replace(at..at, "\n");
            }
        }
        for anchor in &anchors {
            assert!(anchor.resolve(&buf) <= buf.len_chars());
        }
        // The version/log invariant documented on Buffer.
        assert_eq!(
            buf.version() - buf.edit_log_base_version(),
            u64::try_from(buf.edit_log_len()).unwrap_or(u64::MAX)
        );
    }
    check_buffer(&buf, data);

    // Pruning past some anchors: resolution becomes approximate but must
    // stay in range.
    let prune_at = pick(data, 5, usize::try_from(buf.version()).unwrap_or(0) + 2);
    buf.prune_edit_log(u64::try_from(prune_at).unwrap_or(u64::MAX));
    for anchor in &anchors {
        assert!(anchor.resolve(&buf) <= buf.len_chars());
    }
});
