//! Adversarial regression tests for buffer load/save paths
//! (issue #808): streaming-decoder chunk-split equivalence,
//! live line-ending counts under random edits, and large
//! single-line / many-line shapes. Deterministic (fixed-seed
//! PRNG): the same cases run on every invocation.

use kestrel_buffer::{Buffer, LoadOptions};
use std::io::{self, Cursor, Read};

/// Minimal deterministic PRNG (SplitMix-style LCG step).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
}

/// Reader returning at most `step` bytes per call, exercising
/// read-boundary handling in the loader.
struct SlowReader<'a> {
    data: &'a [u8],
    pos: usize,
    step: usize,
}

impl Read for SlowReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.step.min(out.len()).min(self.data.len() - self.pos);
        out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn load_chunked(data: &[u8], chunk: usize) -> Buffer {
    let opts = LoadOptions {
        chunk_size: chunk,
        ..Default::default()
    };
    Buffer::load_with_options(Cursor::new(data), &opts).unwrap()
}

/// Decoding must not depend on where reads split: the UTF-8
/// decoder's incomplete-sequence carry and the UTF-16 decoder's
/// odd-byte / high-surrogate holds exist precisely so chunked
/// loads equal one-shot loads — text, replacement count,
/// encoding choice, line-ending counts and the binary flag
/// included. Any divergence means a split landed wrong and a
/// save would bake in different bytes than the file held.
#[test]
fn chunk_split_equivalence_random_bytes() {
    let mut rng = Lcg(0x0123_4567_89ab_cdef);
    for case in 0..300 {
        let len = (rng.next() % 600) as usize;
        let mut data = Vec::with_capacity(len);
        for _ in 0..len {
            // Mix raw bytes incl. invalid UTF-8 / UTF-16 bait so
            // every decoder boundary (BOM prefixes, multi-byte
            // leads, surrogate halves, NULs, CR/LF) gets split.
            let r = rng.next();
            let b = match r % 8 {
                0 => (r % 256) as u8,
                1 => [0x00, 0xFF, 0xFE, 0xEF, 0xBB, 0xBF, 0x0D, 0x0A][(r as usize) % 8],
                2 => (r % 128) as u8,
                3 => [0xC3, 0xA9, 0xE2, 0x82, 0xAC, 0xF0, 0x9F, 0x98, 0x80][(r as usize) % 9],
                4 => [0xD8, 0x00, 0xDC, 0x61][(r as usize) % 4],
                _ => (r % 256) as u8,
            };
            data.push(b);
        }
        let base = load_chunked(&data, 64 * 1024);
        let bm = base.load_metadata();
        for chunk in [1usize, 2, 3, 5, 7, 16, 64] {
            let b = load_chunked(&data, chunk);
            let m = b.load_metadata();
            assert_eq!(
                b.text(),
                base.text(),
                "case {case} chunk {chunk} text data={data:02x?}"
            );
            assert_eq!(
                m.replacement_count, bm.replacement_count,
                "case {case} chunk {chunk} replacements"
            );
            assert_eq!(
                m.encoding, bm.encoding,
                "case {case} chunk {chunk} encoding"
            );
            assert_eq!(
                m.line_ending_counts, bm.line_ending_counts,
                "case {case} chunk {chunk} line endings"
            );
            assert_eq!(
                m.is_binary, bm.is_binary,
                "case {case} chunk {chunk} binary"
            );
            assert_eq!(m.source_bytes, bm.source_bytes);
        }
        // 1-byte reads through the default chunk size as well.
        let b = Buffer::load(SlowReader {
            data: &data,
            pos: 0,
            step: 1,
        })
        .unwrap();
        assert_eq!(b.text(), base.text(), "case {case} slow-reader text");
        assert_eq!(
            b.load_metadata().replacement_count,
            bm.replacement_count,
            "case {case} slow-reader replacements"
        );
    }
}

/// The live line-ending counts are maintained incrementally by
/// every edit; sequences that split or merge CRLF pairs (insert
/// between `\r` and `\n`, delete one half, paste a trailing
/// `\r` before an existing `\n`) must never drift from a fresh
/// count over the resulting text.
#[test]
fn line_ending_counts_after_random_edits() {
    let pieces = ["a", "\r", "\n", "\r\n", "b\r\n", "\n\n", "\r\r", "é😀", ""];
    let mut rng = Lcg(99);
    for case in 0..200 {
        let mut buf = Buffer::from_text("start\r\nmid\nend\r");
        for step in 0..60 {
            let len = buf.len_chars();
            let at = if len == 0 {
                0
            } else {
                (rng.next() as usize) % (len + 1)
            };
            let piece = pieces[(rng.next() as usize) % pieces.len()];
            match rng.next() % 3 {
                0 => buf.insert(at, piece),
                1 => {
                    let span = (rng.next() as usize) % 4;
                    let end = (at + span).min(len);
                    if end > at {
                        buf.delete(at..end);
                    }
                }
                _ => {
                    let span = (rng.next() as usize) % 4;
                    let end = (at + span).min(len);
                    buf.replace(at..end, piece);
                }
            }
            assert_eq!(
                buf.line_ending(),
                kestrel_buffer::detect_line_endings(&buf.text()),
                "case {case} step {step} text={:?}",
                buf.text()
            );
        }
    }
}

/// Large-file shapes from daily use (10–50 MB inputs): a single
/// 10 MiB line (edits at both ends, mid-line window slice) and
/// a many-line file well over the 8 MiB large-file threshold.
#[test]
fn large_single_line_and_many_lines() {
    let mut text = "x".repeat(10 * 1024 * 1024);
    text.push('\n');
    let mut b = Buffer::load(Cursor::new(text.as_bytes())).unwrap();
    assert!(b.is_large_file());
    assert_eq!(b.line_count(), 2);
    b.insert(0, "HEAD");
    b.insert(b.len_chars() - 1, "TAIL");
    assert!(b.text().starts_with("HEAD"));
    assert_eq!(b.slice(5_000_000..5_000_010), "xxxxxxxxxx");

    let many = "let value = compute(input, 42);\n".repeat(600_000);
    let expected_bytes = many.len() as u64;
    let b2 = Buffer::load(Cursor::new(many.as_bytes())).unwrap();
    assert_eq!(b2.line_count(), 600_001);
    assert_eq!(b2.load_metadata().source_bytes, expected_bytes);
    assert!(b2.is_large_file());
    assert!(!b2.feature_policy().lsp_enabled_by_default);
}
