//! Text layout primitives for Kestrel: grapheme-aware display columns.
//!
//! The core concept is the *display column*: the unit carets, selections and
//! glyph runs are positioned in. Columns are measured over extended grapheme
//! clusters (see the [`width`] module) so that wide CJK glyphs, emoji ZWJ
//! sequences and combining marks line up the way they render, and tabs
//! expand to their tab stops. [`display_columns`] converts a whole line to a
//! column count; [`char_offset_to_column`] / [`column_to_char_offset`] (and
//! their byte-offset counterparts) convert between the column space the UI
//! works in and the scalar/byte offsets the buffer works in.
//!
//! ```
//! use kestrel_text::{column_to_char_offset, display_columns};
//!
//! assert_eq!(display_columns("a中b", 4), 4);
//! assert_eq!(column_to_char_offset("a中b", 2, 4), 1); // inside 中, snaps left
//! ```

pub mod width;

pub use width::{
    byte_offset_to_column, char_offset_to_column, column_to_byte_offset, column_to_char_offset,
    display_columns, grapheme_width,
};
