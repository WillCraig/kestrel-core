//! Fuzz target for text layout (`kestrel-text::layout`).
//!
//! Shapes arbitrary lines with the monospace shaper at adversarial font
//! sizes (NaN, infinities, negatives, denormals — pointer/keyboard input
//! path), then probes caret math: cluster partition invariants, finite
//! non-negative widths, `x_for_column` clamping to the line width,
//! `column_for_x` totality (NaN included per its contract), and
//! LayoutCache behaviour across derived capacities including zero.
//!
//! Run: `cargo fuzz run text_layout` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_text::layout::{FontKey, LayoutCache, MonospaceShaper, Shaper};
use libfuzzer_sys::fuzz_target;

const MAX_CHARS: usize = 512;

fuzz_target!(|data: &[u8]| {
    if data.len() < 9 {
        return;
    }
    let text: String = String::from_utf8_lossy(&data[9..])
        .chars()
        .take(MAX_CHARS)
        .collect();
    let size = f32::from_bits(u32::from_le_bytes([data[0], data[1], data[2], data[3]]));
    let font_size = if data[4] % 3 == 0 {
        size
    } else {
        f32::from(data[4])
    };
    let tab_width = usize::from(data[5]) % 17;
    let ratio = f32::from_bits(u32::from_le_bytes([data[6], data[7], data[8], data[8]]));
    let shaper = MonospaceShaper::new()
        .with_tab_width(tab_width)
        .with_char_width_ratio(ratio);
    let font = FontKey::monospace();

    let laid = shaper.shape(&text, &font, font_size);
    assert_eq!(laid.text(), text);
    // Width is non-negative and never NaN. Extreme-but-finite size x
    // ratio products can overflow to +inf (sanitize_font_size passes
    // finite positives through unbounded); the contract is no-panic
    // and total caret math even then, which is asserted below.
    assert!(
        !laid.width().is_nan() && laid.width() >= 0.0,
        "width not NaN"
    );
    assert_eq!(laid.source_char_count(), text.chars().count());

    // Clusters tile the line's chars contiguously in x order, except
    // gaps over unshaped terminator graphemes ('\n'/'\r' are left
    // unshaped by contract, wherever they occur in the input).
    let text_chars: Vec<char> = text.chars().collect();
    let mut expect_char = 0usize;
    let mut expect_byte = 0usize;
    let mut prev_x = f32::NEG_INFINITY;
    for cluster in laid.clusters() {
        assert!(
            cluster.char_range.start >= expect_char,
            "clusters do not overlap/reverse"
        );
        assert!(
            text_chars[expect_char..cluster.char_range.start]
                .iter()
                .all(|c| *c == '\n' || *c == '\r'),
            "char gaps only over terminators"
        );
        assert_eq!(
            cluster.byte_range.start - expect_byte,
            cluster.char_range.start - expect_char,
            "byte gaps match char gaps (terminators are 1 byte)"
        );
        assert!(!cluster.char_range.is_empty() && !cluster.byte_range.is_empty());
        assert!(cluster.x >= prev_x, "clusters in increasing-x order");
        assert!(!cluster.advance.is_nan() && cluster.advance >= 0.0);
        assert!(!cluster.x.is_nan());
        let contiguous = cluster.char_range.start == expect_char;
        expect_char = cluster.char_range.end;
        expect_byte = cluster.byte_range.end;
        prev_x = cluster.x;
        // Cluster-start columns round-trip through caret math — in the
        // unambiguous case only. Exclusions, all by contract or f32
        // reality: zero-advance clusters own no x range; at/below the
        // first cluster's x, column_for_x returns the first start;
        // terminator gaps shift x_for_column to the previous cluster's
        // end edge; and with denormal-tiny advances f32 x positions
        // collapse (x + advance == x), making inversion impossible.
        let c = cluster.char_range.start;
        let first_x = laid.clusters().first().map_or(0.0, |f| f.x);
        let first_col = laid.clusters().first().map_or(0, |f| f.char_range.start);
        let midpoint_visible = cluster.x + cluster.advance * 0.5 > cluster.x;
        if contiguous
            && cluster.advance > 0.0
            && midpoint_visible
            && cluster.x + cluster.advance > cluster.x
            && laid.x_for_column(c).is_finite()
            && (laid.x_for_column(c) > first_x || c == first_col)
        {
            assert_eq!(
                laid.column_for_x(laid.x_for_column(c)),
                c,
                "cluster start round-trips"
            );
        }
    }
    if laid.clusters().is_empty() {
        // Only empty or terminator-only lines shape to nothing.
        assert!(
            text.chars().all(|c| c == '\n' || c == '\r'),
            "empty clusters only for empty/terminator-only text"
        );
        assert_eq!(laid.width(), 0.0);
    } else {
        // Terminator-only tails may be unshaped; shaped chars are a prefix.
        assert!(expect_char <= text.chars().count());
        assert!(expect_byte <= text.len() && text.is_char_boundary(expect_byte));
    }
    for run in laid.runs() {
        assert!(run.char_range.end <= text.chars().count());
        assert!(run.byte_range.end <= text.len());
        assert!(run.glyph_range.end <= laid.glyphs().len());
        assert!(run.cluster_range.end <= laid.clusters().len());
    }
    for glyph in laid.glyphs() {
        assert!(usize::try_from(glyph.cluster_index).unwrap_or(usize::MAX) < laid.clusters().len());
        assert!(!glyph.x.is_nan() && !glyph.advance.is_nan() && glyph.advance >= 0.0);
    }

    // Caret-math totality over adversarial probes.
    for &size_probe in &[
        font_size,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        -1.0,
        0.0,
    ] {
        let _ = shaper.shape(&text, &font, size_probe);
    }
    for column in [
        0usize,
        1,
        usize::MAX,
        text.chars().count(),
        text.chars().count() + 1,
    ] {
        let x = laid.x_for_column(column);
        assert!(!x.is_nan() && x >= 0.0 && x <= laid.width());
        assert!(laid.column_for_x(x) <= text.chars().count());
    }
    for x in [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        -100.0,
        0.0,
        laid.width(),
        f32::MAX,
    ] {
        assert!(
            laid.column_for_x(x) <= text.chars().count(),
            "column_for_x({x}) in range"
        );
    }

    // Cache: capacities derived incl. 0; hit returns identical content.
    let capacity = usize::from(data[5]) % 5;
    let mut cache = LayoutCache::with_capacity(capacity);
    let first = cache.layout(&text, &font, font_size, &shaper);
    let second = cache.layout(&text, &font, font_size, &shaper);
    assert_eq!(first.text(), second.text());
    assert_eq!(first.width(), second.width());
    cache.resize(capacity % 3);
    let lines: Vec<&str> = text.lines().collect();
    let laid_lines = cache.layout_lines(&lines, &font, font_size, &shaper);
    assert_eq!(laid_lines.len(), lines.len());
    let _ = cache.stats();
});
