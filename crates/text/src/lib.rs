//! Text layout for Kestrel: grapheme-aware display columns, shaping, and
//! line-layout caching.
//!
//! Display columns are measured over extended grapheme clusters (see [`width`]) so that
//! wide CJK glyphs, emoji ZWJ sequences and combining marks line up the way they render,
//! and tabs expand to their tab stops. [`display_columns`] converts a whole line to a
//! column count; [`char_offset_to_column`] / [`column_to_char_offset`] (and their
//! byte-offset counterparts) convert between the column space the UI works in and the
//! scalar/byte offsets the buffer works in. Shaping and the cache live in [`layout`]; see
//! that module for the coordinate model (char columns vs points) shared with the buffer
//! and render crates.
//!
//! ```
//! use kestrel_text::{column_to_char_offset, display_columns};
//!
//! assert_eq!(display_columns("a中b", 4), 4);
//! assert_eq!(column_to_char_offset("a中b", 2, 4), 1); // inside 中, snaps left
//! ```

pub mod layout;
pub mod width;
pub mod wrap;

pub use layout::{
    CacheStats, Cluster, Direction, FontKey, FontMetrics, Glyph, GlyphRun, LaidOutLine,
    LayoutCache, MonospaceShaper, Shaper, DEFAULT_CHAR_WIDTH_RATIO, DEFAULT_FONT_SIZE,
    DEFAULT_TAB_WIDTH,
};
pub use width::{
    byte_offset_to_column, char_grapheme_width, char_offset_to_column, column_to_byte_offset,
    column_to_char_offset, display_columns, grapheme_width,
};
pub use wrap::{
    wrap_line, CharWidth, ColumnWidth, MonospaceWidth, Segment, WidthProvider, WrapConfig, WrapMap,
};
