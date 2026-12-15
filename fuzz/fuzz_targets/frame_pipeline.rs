#![no_main]

//! Fuzz target for the frame pipeline (issue #54): arbitrary file bytes
//! plus an arbitrary viewport must frame, encode, and decode without
//! panicking, and the decoded frame must equal the produced frame.
//!
//! The first 8 bytes select viewport geometry (first row, row count,
//! wrap on/off, width bits — including NaN/inf widths, which the
//! pipeline must sanitize); the rest is lossily decoded document text
//! (the same treatment untrusted files get). One keystroke and one
//! undo are exercised so the edit → wrap-splice → frame path runs too.
//!
//! Run: `cargo fuzz run frame_pipeline` (requires nightly + cargo-fuzz).

use kestrel_editor::{Editor, EditorCommand, EditorConfig, Viewport};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 8 {
        return;
    }
    let first_row = u16::from_le_bytes([data[0], data[1]]) as usize;
    let row_count = u16::from_le_bytes([data[2], data[3]]) as usize;
    let wrap = data[4] & 1 == 1;
    let _reserved = data[5];
    let width = f32::from_le_bytes([data[6], data[7], data[0], data[1]]);
    let text = String::from_utf8_lossy(&data[8..]);

    let config = EditorConfig {
        wrap_enabled: wrap,
        ..Default::default()
    };
    let mut editor = Editor::with_config(kestrel_buffer::Buffer::from_text(&text), config);

    // Keystroke + undo through the full pipeline (edit transaction,
    // undo-tree record, wrap splice), then frame at the fuzzed
    // viewport. Arbitrary width bits include NaN/inf/negative values.
    let _ = editor.handle(EditorCommand::InsertText("x".to_owned()));
    let _ = editor.handle(EditorCommand::Undo);
    let _ = editor.handle(EditorCommand::InsertText("yz".to_owned()));

    let viewport = Viewport::new(first_row, row_count, width);
    let frame = editor.frame(&viewport);
    let blob = kestrel_render::encode::encode(&frame).expect("pipeline frame encodes");
    let decoded = kestrel_render::encode::decode(&blob).expect("own blob decodes");
    assert_eq!(decoded, frame);
});
