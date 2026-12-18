//! Compact, flat, versioned encoding of one frame's display list for the FFI.
//!
//! The Swift shell calls `kestrel_frame(viewport, scale)` and receives the
//! blob produced here. It walks the blob with **zero parsing allocations** —
//! no `String`s, no arrays of objects, no font names — and issues Metal
//! draws directly from the bytes. This module is the canonical description
//! of that wire layout; the summary in `ARCHITECTURE.md` mirrors it.
//!
//! # Wire format v1
//!
//! Every field is packed with no padding. Integers are little-endian;
//! coordinates are IEEE-754 `f32` little-endian. Because primitive tags are
//! single bytes, payloads are frequently unaligned: readers must use
//! unaligned loads (Swift `loadUnaligned`, or `memcpy`), never aligned casts.
//!
//! ## Header (24 bytes)
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 4 | Magic `KDL1` (`4B 44 4C 31`) |
//! | 4 | 2 | Format version, `u16` LE, currently `1` |
//! | 6 | 2 | Flags, `u16` LE, currently `0` (reserved; v1 readers reject others) |
//! | 8 | 4 | Primitive count, `u32` LE |
//! | 12 | 4 | Damage rect count, `u32` LE |
//! | 16 | 4 | Total glyph count, `u32` LE (all glyph runs; for shell pre-sizing) |
//! | 20 | 4 | Total blob length, `u32` LE, header included |
//!
//! ## Damage rects
//!
//! Immediately after the header: `damage_count` rects of 16 bytes each,
//! `x, y, w, h` as `f32` LE. These are the regions the shell must repaint
//! for a partial redraw. An empty damage list means the **whole frame is
//! damaged** (full redraw) — the conservative fallback, never "no repaint".
//!
//! ## Primitives
//!
//! Then `primitive_count` primitives in paint order. Each starts with a
//! 1-byte tag:
//!
//! | Tag | Kind | Payload after the tag |
//! |---|---|---|
//! | `0x01` | Rect | `x, y, w, h: f32`, then `rgba: u32` (20 bytes) |
//! | `0x02` | Glyph run | `x, y: f32`, `rgba: u32`, `glyph_count: u32` (16 bytes), then per glyph `glyph_id: u32`, `dx: f32`, `dy: f32` (12 bytes each) |
//! | `0x03` | Caret | `x, y, h: f32`, then `rgba: u32` (16 bytes) |
//!
//! `rgba` is stored as a little-endian `u32` packing `0xRRGGBBAA` (the same
//! packing [`Primitive`] uses), so byte 0 in memory is
//! alpha. Glyph runs carry **glyph ids and per-glyph positions**, never
//! text: `dx`/`dy` are offsets from the run origin `(x, y)`, so a glyph's
//! draw position is `(x + dx, y + dy)`. A glyph id is meaningful only for
//! the font used to shape the run; the shell resolves ids against its
//! font/atlas cache, and a blob must not be replayed against another font.
//!
//! The blob ends exactly after the last primitive. Readers validate the
//! declared total length before trusting any count.
//!
//! # Example
//!
//! ```
//! use kestrel_render::encode::{decode, encode, DamageRect, EncodedFrame, EncodedGlyph, EncodedPrimitive};
//!
//! let mut frame = EncodedFrame {
//!     damage: vec![DamageRect { x: 0.0, y: 0.0, w: 80.0, h: 16.0 }],
//!     ..Default::default()
//! };
//! frame.primitives.push(EncodedPrimitive::GlyphRun {
//!     x: 8.0,
//!     y: 20.0,
//!     rgba: 0xf8f8f2ff,
//!     glyphs: vec![EncodedGlyph { glyph_id: 68, dx: 0.0, dy: 0.0 }],
//! });
//!
//! let blob = encode(&frame).expect("finite frame encodes");
//! assert_eq!(decode(&blob).expect("own blob decodes"), frame);
//! ```

use super::{DisplayList, Primitive};

/// Wire magic identifying a Kestrel display-list blob: `KDL1`.
pub const FORMAT_MAGIC: [u8; 4] = *b"KDL1";
/// Current wire format version written by this module.
pub const FORMAT_VERSION: u16 = 1;
/// Size in bytes of the fixed frame header.
pub const HEADER_SIZE: usize = 24;

const TAG_RECT: u8 = 0x01;
const TAG_GLYPH_RUN: u8 = 0x02;
const TAG_CARET: u8 = 0x03;

/// One damaged (to-be-repainted) rectangle, in points.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DamageRect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width; must be finite and non-negative.
    pub w: f32,
    /// Height; must be finite and non-negative.
    pub h: f32,
}

/// One positioned glyph within a run. See the module docs for how `dx`/`dy`
/// combine with the run origin.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EncodedGlyph {
    /// Font-specific glyph id (e.g. a CoreText glyph id for the shaping font).
    pub glyph_id: u32,
    /// Horizontal offset from the run origin, in points.
    pub dx: f32,
    /// Vertical offset from the run origin, in points.
    pub dy: f32,
}

/// A draw primitive in wire-canonical form: glyph runs hold ids and
/// positions instead of the text [`Primitive::GlyphRun`] carries.
#[derive(Debug, Clone, PartialEq)]
pub enum EncodedPrimitive {
    /// Axis-aligned filled rectangle (backgrounds, selections, line highlight).
    Rect {
        /// Left edge.
        x: f32,
        /// Top edge.
        y: f32,
        /// Width; must be finite and non-negative.
        w: f32,
        /// Height; must be finite and non-negative.
        h: f32,
        /// Fill colour packed `0xRRGGBBAA`.
        rgba: u32,
    },
    /// A run of shaped glyphs sharing one origin and colour.
    GlyphRun {
        /// Run origin x; glyph draw x is `x + glyph.dx`.
        x: f32,
        /// Run origin y; glyph draw y is `y + glyph.dy`.
        y: f32,
        /// Colour packed `0xRRGGBBAA`.
        rgba: u32,
        /// Glyphs in logical order with positions relative to `(x, y)`.
        glyphs: Vec<EncodedGlyph>,
    },
    /// Text caret.
    Caret {
        /// Left edge.
        x: f32,
        /// Top edge.
        y: f32,
        /// Height; must be finite and non-negative.
        h: f32,
        /// Colour packed `0xRRGGBBAA`.
        rgba: u32,
    },
}

/// One frame: damage regions plus primitives in paint order.
///
/// An empty `damage` list means the whole frame is damaged (full redraw);
/// see the module docs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EncodedFrame {
    /// Rectangles the shell must repaint; empty means full redraw.
    pub damage: Vec<DamageRect>,
    /// Primitives in paint order.
    pub primitives: Vec<EncodedPrimitive>,
}

impl EncodedFrame {
    /// Whether this frame damages everything (empty damage list).
    pub fn is_full_redraw(&self) -> bool {
        self.damage.is_empty()
    }
}

/// Resolves characters to glyph ids and advances for
/// [`frame_from_display_list`].
///
/// This is the simple fallback mapping for the text-carrying
/// [`Primitive::GlyphRun`]: real shaping (ligatures, combining marks,
/// complex scripts) must build [`EncodedPrimitive::GlyphRun`]s directly
/// from the shaping trait in `kestrel-text`, as the FFI contract describes.
pub trait GlyphMapper {
    /// Returns `(glyph_id, advance_in_points)` for `ch`.
    fn map(&mut self, ch: char) -> (u32, f32);
}

impl<F: FnMut(char) -> (u32, f32)> GlyphMapper for F {
    fn map(&mut self, ch: char) -> (u32, f32) {
        self(ch)
    }
}

/// Converts a text-carrying display list into wire-canonical form.
///
/// Rects and carets pass through unchanged. Each glyph run's text is mapped
/// character by character: glyph *n* sits at `dx` equal to the sum of the
/// advances of the preceding characters, `dy == 0`. Paint order is kept.
pub fn frame_from_display_list(
    list: &DisplayList,
    damage: Vec<DamageRect>,
    mapper: &mut dyn GlyphMapper,
) -> EncodedFrame {
    let primitives = list
        .iter()
        .map(|p| match p {
            Primitive::Rect { x, y, w, h, rgba } => EncodedPrimitive::Rect {
                x: *x,
                y: *y,
                w: *w,
                h: *h,
                rgba: *rgba,
            },
            Primitive::GlyphRun { x, y, text, rgba } => {
                let mut dx = 0.0f32;
                let mut glyphs = Vec::with_capacity(text.len());
                for ch in text.chars() {
                    let (glyph_id, advance) = mapper.map(ch);
                    glyphs.push(EncodedGlyph {
                        glyph_id,
                        dx,
                        dy: 0.0,
                    });
                    dx += advance;
                }
                EncodedPrimitive::GlyphRun {
                    x: *x,
                    y: *y,
                    rgba: *rgba,
                    glyphs,
                }
            }
            Primitive::Caret { x, y, h, rgba } => EncodedPrimitive::Caret {
                x: *x,
                y: *y,
                h: *h,
                rgba: *rgba,
            },
        })
        .collect();
    EncodedFrame { damage, primitives }
}

/// Why a frame could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// A coordinate or size was NaN or infinite; payload names the field kind.
    NonFinite(&'static str),
    /// A width or height was negative.
    NegativeSize,
    /// A count did not fit the wire `u32` fields.
    CountOverflow,
    /// The total blob length overflowed `usize` or the wire `u32` length.
    LengthOverflow,
}

/// Why a blob could not be decoded. Every variant is returned, never
/// panicked, for arbitrary input bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The first four bytes were not [`FORMAT_MAGIC`].
    BadMagic,
    /// Format version other than [`FORMAT_VERSION`].
    UnsupportedVersion(u16),
    /// Reserved flags were non-zero (unknown to a v1 reader).
    UnsupportedFlags(u16),
    /// Declared total length differed from the actual slice length.
    LengthMismatch {
        /// Total length declared in the header.
        declared: u32,
        /// Actual slice length.
        actual: usize,
    },
    /// A field extended past the end of the blob.
    Truncated {
        /// Offset where the field starts.
        offset: usize,
        /// Bytes the field needed.
        needed: usize,
    },
    /// Unknown primitive tag.
    InvalidTag {
        /// Offset of the tag byte.
        offset: usize,
        /// The tag byte value.
        tag: u8,
    },
    /// A float was non-finite, or a width/height was negative.
    InvalidValue {
        /// Offset of the offending field.
        offset: usize,
    },
    /// Counts consumed fewer bytes than the declared total length.
    TrailingBytes {
        /// Offset of the first unconsumed byte.
        offset: usize,
    },
}

fn finite(v: f32, field: &'static str) -> Result<(), EncodeError> {
    if v.is_finite() {
        Ok(())
    } else {
        Err(EncodeError::NonFinite(field))
    }
}

fn size(v: f32, field: &'static str) -> Result<(), EncodeError> {
    finite(v, field)?;
    if v < 0.0 {
        Err(EncodeError::NegativeSize)
    } else {
        Ok(())
    }
}

fn checked_len(frame: &EncodedFrame) -> Result<usize, EncodeError> {
    let fit = |n: usize| u32::try_from(n).map_err(|_| EncodeError::CountOverflow);
    fit(frame.primitives.len())?;
    fit(frame.damage.len())?;
    let mut total = HEADER_SIZE
        .checked_add(
            frame
                .damage
                .len()
                .checked_mul(16)
                .ok_or(EncodeError::LengthOverflow)?,
        )
        .ok_or(EncodeError::LengthOverflow)?;
    for d in &frame.damage {
        finite(d.x, "damage.x")?;
        finite(d.y, "damage.y")?;
        size(d.w, "damage.w")?;
        size(d.h, "damage.h")?;
    }
    for p in &frame.primitives {
        total = total
            .checked_add(match p {
                EncodedPrimitive::Rect { x, y, w, h, .. } => {
                    finite(*x, "rect.x")?;
                    finite(*y, "rect.y")?;
                    size(*w, "rect.w")?;
                    size(*h, "rect.h")?;
                    21
                }
                EncodedPrimitive::GlyphRun { x, y, glyphs, .. } => {
                    finite(*x, "glyph_run.x")?;
                    finite(*y, "glyph_run.y")?;
                    fit(glyphs.len())?;
                    for g in glyphs {
                        finite(g.dx, "glyph.dx")?;
                        finite(g.dy, "glyph.dy")?;
                    }
                    17usize
                        .checked_add(
                            glyphs
                                .len()
                                .checked_mul(12)
                                .ok_or(EncodeError::LengthOverflow)?,
                        )
                        .ok_or(EncodeError::LengthOverflow)?
                }
                EncodedPrimitive::Caret { x, y, h, .. } => {
                    finite(*x, "caret.x")?;
                    finite(*y, "caret.y")?;
                    size(*h, "caret.h")?;
                    17
                }
            })
            .ok_or(EncodeError::LengthOverflow)?;
    }
    let glyph_total = frame.primitives.iter().try_fold(0usize, |acc, p| {
        acc.checked_add(match p {
            EncodedPrimitive::GlyphRun { glyphs, .. } => glyphs.len(),
            _ => 0,
        })
        .ok_or(EncodeError::LengthOverflow)
    })?;
    fit(glyph_total)?;
    u32::try_from(total).map_err(|_| EncodeError::LengthOverflow)?;
    Ok(total)
}

/// Exact number of bytes [`encode`] will produce for `frame`, validating
/// every float and size in the process.
pub fn encoded_len(frame: &EncodedFrame) -> Result<usize, EncodeError> {
    checked_len(frame)
}

struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) {
        self.buf[self.pos..self.pos + bytes.len()].copy_from_slice(bytes);
        self.pos += bytes.len();
    }
    fn u16le(&mut self, v: u16) {
        self.put(&v.to_le_bytes());
    }
    fn u32le(&mut self, v: u32) {
        self.put(&v.to_le_bytes());
    }
    fn f32le(&mut self, v: f32) {
        self.put(&v.to_le_bytes());
    }
    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.f32le(x);
        self.f32le(y);
        self.f32le(w);
        self.f32le(h);
    }
}

/// Encodes `frame` into a freshly allocated blob. Allocates exactly once;
/// use [`encode_into`] to reuse a buffer across frames.
///
/// # Errors
///
/// Returns [`EncodeError`] for non-finite coordinates, negative sizes, or
/// counts/lengths that overflow the wire fields.
pub fn encode(frame: &EncodedFrame) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    encode_into(frame, &mut out)?;
    Ok(out)
}

/// Encodes `frame` into `out`, replacing its contents. The buffer is
/// resized once to the exact blob length, so a reused buffer does not
/// reallocate between frames of similar size.
pub fn encode_into(frame: &EncodedFrame, out: &mut Vec<u8>) -> Result<(), EncodeError> {
    let len = checked_len(frame)?;
    out.clear();
    out.resize(len, 0);
    let mut w = Writer { buf: out, pos: 0 };
    w.put(&FORMAT_MAGIC);
    w.u16le(FORMAT_VERSION);
    w.u16le(0);
    // Counts were range-checked in checked_len.
    w.u32le(frame.primitives.len() as u32);
    w.u32le(frame.damage.len() as u32);
    let glyph_total: usize = frame
        .primitives
        .iter()
        .map(|p| match p {
            EncodedPrimitive::GlyphRun { glyphs, .. } => glyphs.len(),
            _ => 0,
        })
        .sum();
    w.u32le(glyph_total as u32);
    w.u32le(len as u32);
    for d in &frame.damage {
        w.rect(d.x, d.y, d.w, d.h);
    }
    for p in &frame.primitives {
        match p {
            EncodedPrimitive::Rect {
                x,
                y,
                w: pw,
                h,
                rgba,
            } => {
                w.put(&[TAG_RECT]);
                w.rect(*x, *y, *pw, *h);
                w.u32le(*rgba);
            }
            EncodedPrimitive::GlyphRun { x, y, rgba, glyphs } => {
                w.put(&[TAG_GLYPH_RUN]);
                w.f32le(*x);
                w.f32le(*y);
                w.u32le(*rgba);
                w.u32le(glyphs.len() as u32);
                for g in glyphs {
                    w.u32le(g.glyph_id);
                    w.f32le(g.dx);
                    w.f32le(g.dy);
                }
            }
            EncodedPrimitive::Caret { x, y, h, rgba } => {
                w.put(&[TAG_CARET]);
                w.f32le(*x);
                w.f32le(*y);
                w.f32le(*h);
                w.u32le(*rgba);
            }
        }
    }
    debug_assert_eq!(w.pos, len);
    Ok(())
}

/// Converts `list` with `damage` and encodes it in one call; the FFI
/// convenience used by the shell-facing frame path.
pub fn encode_display_list(
    list: &DisplayList,
    damage: Vec<DamageRect>,
    mapper: &mut dyn GlyphMapper,
) -> Result<Vec<u8>, EncodeError> {
    encode(&frame_from_display_list(list, damage, mapper))
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated {
            offset: self.pos,
            needed: n,
        })?;
        let slice = self.buf.get(self.pos..end).ok_or(DecodeError::Truncated {
            offset: self.pos,
            needed: n,
        })?;
        self.pos = end;
        Ok(slice)
    }
    fn u16le(&mut self) -> Result<u16, DecodeError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32le(&mut self) -> Result<u32, DecodeError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn f32le(&mut self) -> Result<(f32, usize), DecodeError> {
        let offset = self.pos;
        let b = self.take(4)?;
        Ok((f32::from_le_bytes([b[0], b[1], b[2], b[3]]), offset))
    }
    fn coord(&mut self) -> Result<f32, DecodeError> {
        let (v, offset) = self.f32le()?;
        if v.is_finite() {
            Ok(v)
        } else {
            Err(DecodeError::InvalidValue { offset })
        }
    }
    fn size(&mut self) -> Result<f32, DecodeError> {
        let v = self.coord()?;
        if v < 0.0 {
            Err(DecodeError::InvalidValue {
                offset: self.pos - 4,
            })
        } else {
            Ok(v)
        }
    }
    fn rect(&mut self) -> Result<(f32, f32, f32, f32), DecodeError> {
        Ok((self.coord()?, self.coord()?, self.size()?, self.size()?))
    }
}

/// Decodes a blob produced by [`encode`] back into owned form.
///
/// This decoder exists for tests and tooling; the Swift shell walks the
/// bytes directly. It never panics on arbitrary input and never allocates
/// based on a declared count before checking that many bytes are present,
/// so a forged header cannot force a huge allocation.
///
/// # Errors
///
/// See [`DecodeError`]: bad magic, unsupported version/flags, length
/// mismatch, truncation, unknown tags, non-finite or negative fields, and
/// trailing bytes are all errors.
pub fn decode(bytes: &[u8]) -> Result<EncodedFrame, DecodeError> {
    let mut r = Reader { buf: bytes, pos: 0 };
    let magic = r.take(4)?;
    if magic != FORMAT_MAGIC {
        return Err(DecodeError::BadMagic);
    }
    let version = r.u16le()?;
    if version != FORMAT_VERSION {
        return Err(DecodeError::UnsupportedVersion(version));
    }
    let flags = r.u16le()?;
    if flags != 0 {
        return Err(DecodeError::UnsupportedFlags(flags));
    }
    let primitive_count = r.u32le()? as usize;
    let damage_count = r.u32le()? as usize;
    let glyph_total_declared = r.u32le()?;
    let glyph_total_offset = r.pos - 4;
    let declared = r.u32le()?;
    if declared as usize != bytes.len() {
        return Err(DecodeError::LengthMismatch {
            declared,
            actual: bytes.len(),
        });
    }
    // Reject impossible counts before allocating from them.
    let _ = damage_count
        .checked_mul(16)
        .filter(|n| bytes.len() - r.pos >= *n)
        .ok_or(DecodeError::Truncated {
            offset: r.pos,
            needed: damage_count.saturating_mul(16),
        })?;
    let mut damage = Vec::with_capacity(damage_count);
    for _ in 0..damage_count {
        let (x, y, w, h) = r.rect()?;
        damage.push(DamageRect { x, y, w, h });
    }
    // Every primitive occupies at least one byte (its tag), so the
    // remaining length bounds a safe capacity.
    let mut primitives = Vec::with_capacity(primitive_count.min(bytes.len() - r.pos));
    let mut glyph_total = 0usize;
    for _ in 0..primitive_count {
        let tag_offset = r.pos;
        let tag = r.take(1)?[0];
        let p = match tag {
            TAG_RECT => {
                let (x, y, w, h) = r.rect()?;
                EncodedPrimitive::Rect {
                    x,
                    y,
                    w,
                    h,
                    rgba: r.u32le()?,
                }
            }
            TAG_GLYPH_RUN => {
                let x = r.coord()?;
                let y = r.coord()?;
                let rgba = r.u32le()?;
                let n = r.u32le()? as usize;
                let _ = n
                    .checked_mul(12)
                    .filter(|b| bytes.len() - r.pos >= *b)
                    .ok_or(DecodeError::Truncated {
                        offset: r.pos,
                        needed: n.saturating_mul(12),
                    })?;
                glyph_total += n;
                let mut glyphs = Vec::with_capacity(n);
                for _ in 0..n {
                    let glyph_id = r.u32le()?;
                    let dx = r.coord()?;
                    let dy = r.coord()?;
                    glyphs.push(EncodedGlyph { glyph_id, dx, dy });
                }
                EncodedPrimitive::GlyphRun { x, y, rgba, glyphs }
            }
            TAG_CARET => {
                let x = r.coord()?;
                let y = r.coord()?;
                let h = r.size()?;
                EncodedPrimitive::Caret {
                    x,
                    y,
                    h,
                    rgba: r.u32le()?,
                }
            }
            other => {
                return Err(DecodeError::InvalidTag {
                    offset: tag_offset,
                    tag: other,
                });
            }
        };
        primitives.push(p);
    }
    if r.pos != bytes.len() {
        return Err(DecodeError::TrailingBytes { offset: r.pos });
    }
    if glyph_total as u64 != u64::from(glyph_total_declared) {
        return Err(DecodeError::InvalidValue {
            offset: glyph_total_offset,
        });
    }
    Ok(EncodedFrame { damage, primitives })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;

    fn sample_frame() -> EncodedFrame {
        EncodedFrame {
            damage: vec![
                DamageRect {
                    x: 0.0,
                    y: 0.0,
                    w: 800.0,
                    h: 20.0,
                },
                DamageRect {
                    x: -4.0,
                    y: 40.0,
                    w: 10.5,
                    h: 0.0,
                },
            ],
            primitives: vec![
                EncodedPrimitive::Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 800.0,
                    h: 20.0,
                    rgba: 0x282a36ff,
                },
                EncodedPrimitive::GlyphRun {
                    x: 8.0,
                    y: 16.0,
                    rgba: 0xf8f8f2ff,
                    glyphs: vec![
                        EncodedGlyph {
                            glyph_id: 68,
                            dx: 0.0,
                            dy: 0.0,
                        },
                        EncodedGlyph {
                            glyph_id: 69,
                            dx: 7.5,
                            dy: -0.5,
                        },
                    ],
                },
                EncodedPrimitive::Caret {
                    x: 15.0,
                    y: 4.0,
                    h: 14.0,
                    rgba: 0xf8f8f2ff,
                },
                EncodedPrimitive::GlyphRun {
                    x: 0.0,
                    y: 0.0,
                    rgba: 0,
                    glyphs: vec![],
                },
            ],
        }
    }

    #[test]
    fn round_trip_preserves_everything() {
        let frame = sample_frame();
        let blob = encode(&frame).unwrap();
        assert_eq!(blob.len(), encoded_len(&frame).unwrap());
        assert_eq!(decode(&blob).unwrap(), frame);
    }

    #[test]
    fn empty_frame_is_header_only_and_full_redraw() {
        let frame = EncodedFrame::default();
        assert!(frame.is_full_redraw());
        let blob = encode(&frame).unwrap();
        assert_eq!(blob.len(), HEADER_SIZE);
        assert_eq!(decode(&blob).unwrap(), frame);
        assert!(!sample_frame().is_full_redraw());
    }

    #[test]
    fn golden_layout_is_pinned() {
        // Hand-derived from the module-docs table: header, one damage rect,
        // one caret. This pins the format Swift walks.
        let frame = EncodedFrame {
            damage: vec![DamageRect {
                x: 1.0,
                y: 2.0,
                w: 3.0,
                h: 4.0,
            }],
            primitives: vec![EncodedPrimitive::Caret {
                x: 5.0,
                y: 6.0,
                h: 7.0,
                rgba: 0x11223344,
            }],
        };
        let blob = encode(&frame).unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(b"KDL1");
        expected.extend_from_slice(&1u16.to_le_bytes()); // version
        expected.extend_from_slice(&0u16.to_le_bytes()); // flags
        expected.extend_from_slice(&1u32.to_le_bytes()); // primitives
        expected.extend_from_slice(&1u32.to_le_bytes()); // damage
        expected.extend_from_slice(&0u32.to_le_bytes()); // glyphs
        expected.extend_from_slice(&57u32.to_le_bytes()); // total: 24+16+17
        for v in [1.0f32, 2.0, 3.0, 4.0] {
            expected.extend_from_slice(&v.to_le_bytes());
        }
        expected.push(0x03);
        for v in [5.0f32, 6.0, 7.0] {
            expected.extend_from_slice(&v.to_le_bytes());
        }
        expected.extend_from_slice(&0x11223344u32.to_le_bytes());
        assert_eq!(blob, expected);
    }

    #[test]
    fn display_list_adapter_maps_glyphs_with_advances() {
        let mut list = DisplayList::default();
        list.push(Primitive::Rect {
            x: 0.0,
            y: 0.0,
            w: 9.0,
            h: 9.0,
            rgba: 1,
        });
        list.push(Primitive::GlyphRun {
            x: 8.0,
            y: 16.0,
            text: "ab".into(),
            rgba: 2,
        });
        list.push(Primitive::Caret {
            x: 1.0,
            y: 2.0,
            h: 3.0,
            rgba: 4,
        });
        let mut mapper = |ch: char| (ch as u32, 7.5f32);
        let frame = frame_from_display_list(&list, vec![], &mut mapper);
        assert!(frame.is_full_redraw());
        match &frame.primitives[1] {
            EncodedPrimitive::GlyphRun { x, y, glyphs, .. } => {
                assert_eq!((*x, *y), (8.0, 16.0));
                assert_eq!(
                    glyphs[0],
                    EncodedGlyph {
                        glyph_id: u32::from(b'a'),
                        dx: 0.0,
                        dy: 0.0
                    }
                );
                assert_eq!(glyphs[1].dx, 7.5);
            }
            other => panic!("expected glyph run, got {other:?}"),
        }
        // And the converted frame encodes and decodes identically.
        let blob = encode_display_list(&list, vec![], &mut mapper).unwrap();
        assert_eq!(decode(&blob).unwrap(), frame);
    }

    #[test]
    fn encode_rejects_non_finite_and_negative_sizes() {
        let mut f = sample_frame();
        f.primitives[0] = EncodedPrimitive::Rect {
            x: f32::NAN,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            rgba: 0,
        };
        assert!(matches!(encode(&f), Err(EncodeError::NonFinite(_))));
        f.primitives[0] = EncodedPrimitive::Rect {
            x: 0.0,
            y: 0.0,
            w: -1.0,
            h: 1.0,
            rgba: 0,
        };
        assert_eq!(encode(&f), Err(EncodeError::NegativeSize));
        f.damage[0].h = f32::INFINITY;
        assert!(matches!(encode(&f), Err(EncodeError::NonFinite(_))));
    }

    #[test]
    fn decode_rejects_corruption_without_panicking() {
        let blob = encode(&sample_frame()).unwrap();
        assert_eq!(
            decode(&[]),
            Err(DecodeError::Truncated {
                offset: 0,
                needed: 4
            })
        );
        let mut b = blob.clone();
        b[0] = b'X';
        assert_eq!(decode(&b), Err(DecodeError::BadMagic));
        let mut b = blob.clone();
        b[4] = 9; // version low byte
        assert_eq!(decode(&b), Err(DecodeError::UnsupportedVersion(9)));
        let mut b = blob.clone();
        b[6] = 1; // flags
        assert_eq!(decode(&b), Err(DecodeError::UnsupportedFlags(1)));
        let mut b = blob.clone();
        b[20] = 1; // declared total length low byte
        assert!(matches!(
            decode(&b),
            Err(DecodeError::LengthMismatch { .. })
        ));
        // Truncation at every length must be an error, never a panic.
        for n in 0..blob.len() {
            assert!(decode(&blob[..n]).is_err(), "prefix {n}");
        }
        // Trailing byte (with declared length fixed up) is rejected.
        let mut b = blob.clone();
        b.push(0);
        let new_len = b.len() as u32;
        b[20..24].copy_from_slice(&new_len.to_le_bytes());
        assert_eq!(
            decode(&b),
            Err(DecodeError::TrailingBytes { offset: blob.len() })
        );
        // Unknown tag: first primitive tag sits after header + 2 damage rects.
        let mut b = blob.clone();
        b[HEADER_SIZE + 32] = 0x7f;
        assert_eq!(
            decode(&b),
            Err(DecodeError::InvalidTag {
                offset: HEADER_SIZE + 32,
                tag: 0x7f
            })
        );
        // Forged huge glyph count in a tiny blob: checked before allocating.
        let mut b = blob.clone();
        // Glyph-run starts after header + damage + rect; its count field
        // follows tag(1) + x,y,rgba(12).
        let count_at = HEADER_SIZE + 32 + 21 + 1 + 12;
        b[count_at..count_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(decode(&b), Err(DecodeError::Truncated { .. })));
        // Lying glyph-total header field is rejected (canonical re-encode).
        let mut b = blob.clone();
        b[16] = 9;
        assert_eq!(decode(&b), Err(DecodeError::InvalidValue { offset: 16 }));
    }

    fn finite_f32() -> Gen<f32> {
        gens::f32()
            .allow_nan(true)
            .allow_infinity(true)
            .filter(|v| v.is_finite())
    }
    fn size_f32() -> Gen<f32> {
        finite_f32().filter(|v| *v >= 0.0)
    }
    fn any_u32() -> Gen<u32> {
        gens::u32_range(u32::MIN..=u32::MAX)
    }
    fn damage_strategy() -> Gen<DamageRect> {
        gens::tuple((finite_f32(), finite_f32(), size_f32(), size_f32()))
            .map(|(x, y, w, h)| DamageRect { x, y, w, h })
    }
    fn glyph_strategy() -> Gen<EncodedGlyph> {
        gens::tuple((any_u32(), finite_f32(), finite_f32()))
            .map(|(glyph_id, dx, dy)| EncodedGlyph { glyph_id, dx, dy })
    }
    fn primitive_strategy() -> Gen<EncodedPrimitive> {
        gens::one_of(vec![
            gens::tuple((
                finite_f32(),
                finite_f32(),
                size_f32(),
                size_f32(),
                any_u32(),
            ))
            .map(|(x, y, w, h, rgba)| EncodedPrimitive::Rect { x, y, w, h, rgba }),
            gens::tuple((
                finite_f32(),
                finite_f32(),
                any_u32(),
                gens::vec(glyph_strategy(), 0..12),
            ))
            .map(|(x, y, rgba, glyphs)| EncodedPrimitive::GlyphRun {
                x,
                y,
                rgba,
                glyphs,
            }),
            gens::tuple((finite_f32(), finite_f32(), size_f32(), any_u32()))
                .map(|(x, y, h, rgba)| EncodedPrimitive::Caret { x, y, h, rgba }),
        ])
    }

    #[test]
    fn arbitrary_frames_round_trip() {
        property(
            gens::tuple((
                gens::vec(damage_strategy(), 0..6),
                gens::vec(primitive_strategy(), 0..10),
            )),
            |_cx, (damage, primitives): (Vec<DamageRect>, Vec<EncodedPrimitive>)| {
                let frame = EncodedFrame { damage, primitives };
                let blob = encode(&frame).unwrap();
                prop_assert_eq!(blob.len(), encoded_len(&frame).unwrap());
                prop_assert_eq!(decode(&blob).unwrap(), frame);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        property(gens::bytes_len(0..300), |_cx, bytes: Vec<u8>| {
            let _ = decode(&bytes);
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn mutated_blobs_never_panic() {
        property(
            gens::tuple((
                gens::usize_range(0..=63),
                gens::u8_range(0..=255),
                gens::usize_range(0..=63),
            )),
            |_cx, (byte, value, cut): (usize, u8, usize)| {
                let mut blob = encode(&sample_frame()).unwrap();
                let n = blob.len();
                if byte < n {
                    blob[byte % n] = value;
                }
                let keep = (cut % (blob.len() + 1)).min(blob.len());
                let _ = decode(&blob[..keep]);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
