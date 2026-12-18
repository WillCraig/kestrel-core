//! Chunked, lazy loading of files into a [`Buffer`].
//!
//! Loading streams the reader in chunks and decodes incrementally, so peak
//! memory stays close to the rope itself (well under 3x the file size) and
//! the first viewport can be painted before the whole file has been read:
//! [`Buffer::load_with_progress`] invokes its callback after every chunk with
//! the partially-loaded buffer.
//!
//! Supported encodings are UTF-8 (with or without a BOM), UTF-16 LE/BE
//! (detected from the BOM, or — for BOM-less files — by a conservative
//! NUL-position heuristic over an initial sample), and UTF-32 LE/BE
//! (detected from the BOM only; issue #679). Invalid bytes are always
//! replaced with U+FFFD and flagged in [`LoadMetadata`]; loading never
//! panics on malformed input.
//!
//! Line endings are preserved verbatim in the rope and detected into a
//! [`LoadMetadata`] summary, so [`Buffer::write_to`] reproduces LF, CRLF, CR
//! and mixed-ending files byte-for-byte (in the file's original encoding).
//!
//! Files at or over [`LargeFileMode`]'s threshold are classified as large
//! files; see [`LargeFileMode`] for the feature-degradation policy.

use crate::Buffer;
use std::fmt;
use std::io::{self, Read, Write};

/// Default raw read chunk size for streaming loads.
pub const DEFAULT_CHUNK_SIZE: usize = 64 * 1024;

/// Default large-file threshold: files at or over this size (8 MiB) open in
/// large-file mode. Matches the policy described in ARCHITECTURE.md.
pub const DEFAULT_LARGE_FILE_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;

/// Bytes sampled before encoding detection. First paint is delayed by at
/// most this many bytes so BOMs / UTF-16 heuristics see enough evidence.
const SAMPLE_SIZE: usize = 2048;

/// Hard cap on the scratch read buffer, whatever `chunk_size` was requested.
const MAX_CHUNK_SIZE: usize = 1024 * 1024;

/// Character substituted for invalid input bytes.
const REPLACEMENT: char = '\u{FFFD}';

/// Text encoding detected for a loaded file.
///
/// ```
/// use kestrel_buffer::{detect_encoding, Encoding};
/// assert_eq!(detect_encoding(&[0xFF, 0xFE, b'a', 0]), Encoding::Utf16Le);
/// assert_eq!(detect_encoding(b"hello\n"), Encoding::Utf8);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    /// UTF-8 (BOM presence is tracked separately in [`LoadMetadata::had_bom`]).
    Utf8,
    /// UTF-16 little-endian.
    Utf16Le,
    /// UTF-16 big-endian.
    Utf16Be,
    /// UTF-32 little-endian (issue #679).
    Utf32Le,
    /// UTF-32 big-endian (issue #679).
    Utf32Be,
}

impl Encoding {
    /// The byte order mark written for this encoding when a BOM is preserved.
    pub fn bom(self) -> &'static [u8] {
        match self {
            Encoding::Utf8 => &[0xEF, 0xBB, 0xBF],
            Encoding::Utf16Le => &[0xFF, 0xFE],
            Encoding::Utf16Be => &[0xFE, 0xFF],
            Encoding::Utf32Le => &[0xFF, 0xFE, 0x00, 0x00],
            Encoding::Utf32Be => &[0x00, 0x00, 0xFE, 0xFF],
        }
    }
}

/// Line ending style detected in a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineEnding {
    /// Every line break is LF.
    Lf,
    /// Every line break is CRLF.
    Crlf,
    /// Every line break is a lone CR.
    Cr,
    /// More than one style is present.
    Mixed,
    /// The buffer contains no line breaks.
    None,
}

impl LineEnding {
    /// Newline sequence to use for new lines in this buffer. [`LineEnding::Mixed`]
    /// and [`LineEnding::None`] fall back to LF.
    pub fn newline_str(self) -> &'static str {
        match self {
            LineEnding::Crlf => "\r\n",
            LineEnding::Cr => "\r",
            LineEnding::Lf | LineEnding::Mixed | LineEnding::None => "\n",
        }
    }
}

/// Counts of each line ending style seen in a buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct LineEndingCounts {
    /// Lone LF line breaks.
    pub lf: u64,
    /// CRLF line breaks.
    pub crlf: u64,
    /// Lone CR line breaks.
    pub cr: u64,
}

impl LineEndingCounts {
    /// Total line breaks of all styles.
    pub fn total(self) -> u64 {
        self.lf + self.crlf + self.cr
    }

    /// Classifies the counts into a single [`LineEnding`].
    pub fn classify(self) -> LineEnding {
        let styles = (self.lf > 0) as u8 + (self.crlf > 0) as u8 + (self.cr > 0) as u8;
        match styles {
            0 => LineEnding::None,
            1 if self.crlf > 0 => LineEnding::Crlf,
            1 if self.cr > 0 => LineEnding::Cr,
            1 => LineEnding::Lf,
            _ => LineEnding::Mixed,
        }
    }
}

/// Detects the [`LineEnding`] style of "text".
pub fn detect_line_endings(text: &str) -> LineEnding {
    let mut counter = LineCounter::default();
    counter.observe(text);
    counter.finish().classify()
}

/// Detects the encoding of "sample" from its first bytes.
///
/// A BOM is authoritative: `EF BB BF` is UTF-8, `FF FE` is UTF-16LE and
/// `FE FF` is UTF-16BE — except that the four-byte UTF-32 BOMs are
/// checked first (issue #679): `FF FE 00 00` is UTF-32LE and
/// `00 00 FE FF` is UTF-32BE. That sacrifices the vanishingly rare
/// UTF-16LE file whose first character is U+0000 (its BOM plus a NUL
/// unit is byte-identical to a UTF-32LE BOM), matching the detector
/// precedent of Python and .NET; without it every UTF-32 file decoded
/// as interleaved-NUL UTF-16 and silently transcoded on the first edit.
/// Without a BOM, a conservative heuristic over the
/// first pairs of bytes recognises ASCII-heavy UTF-16 (the high byte of
/// every ASCII code unit is NUL, on a consistent side); anything else is
/// treated as UTF-8. The heuristic is biased towards ASCII: BOM-less
/// UTF-16 full of non-ASCII text may be misread as UTF-8 (lossily), which
/// is the standard trade-off of BOM-less UTF-16 detection.
///
/// The design decision (issue #113) for the inherently ambiguous corner —
/// a short sample whose bytes are simultaneously valid UTF-8-with-NULs
/// and ASCII UTF-16, e.g. `a\0b\0…` — is to prefer the UTF-16 reading
/// (alternating NULs in a text file overwhelmingly mean UTF-16 in
/// practice) but flag it: such detections are reported with
/// [`LoadMetadata::encoding_low_confidence`] set on loaded buffers, so
/// the shell can warn or offer a retry as UTF-8. A single pair (`a\0`)
/// carries no evidence either way and stays UTF-8.
pub fn detect_encoding(sample: &[u8]) -> Encoding {
    detect_encoding_and_bom(sample).0
}

/// `(encoding, bom_len, low_confidence)`: the confidence flag is only set
/// for BOM-less heuristic detections on weak evidence (see
/// [`heuristic_utf16`]); BOM detections are authoritative.
fn detect_encoding_and_bom(sample: &[u8]) -> (Encoding, usize, bool) {
    // UTF-32 BOMs first (issue #679): FF FE 00 00 starts with the
    // UTF-16LE BOM, so the two-byte check must not win.
    if sample.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        (Encoding::Utf32Le, 4, false)
    } else if sample.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        (Encoding::Utf32Be, 4, false)
    } else if sample.starts_with(&[0xFF, 0xFE]) {
        (Encoding::Utf16Le, 2, false)
    } else if sample.starts_with(&[0xFE, 0xFF]) {
        (Encoding::Utf16Be, 2, false)
    } else if sample.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (Encoding::Utf8, 3, false)
    } else {
        match heuristic_utf16(sample) {
            Some(m) => (m.encoding, 0, m.low_confidence),
            None => (Encoding::Utf8, 0, false),
        }
    }
}

struct HeuristicMatch {
    encoding: Encoding,
    low_confidence: bool,
}

/// BOM-less UTF-16 heuristic over the first byte pairs of the sample.
///
/// Two evidence tiers per byte order (little-endian shown):
///
/// - **Perfect**: at least 2 pairs and *every* pair has a non-NUL low byte
///   and a NUL high byte. This is what makes a tiny 4-byte UTF-16LE file
///   (`a\0b\0`) detectable at all.
/// - **Strong**: at least 4 pairs, at least half the high bytes are NUL,
///   strictly more than the opposite side, and at least one pair has a
///   non-NUL low byte (so an all-NUL blob matches neither order).
///
/// A detection is **low confidence** unless it is perfect over at least
/// 16 pairs: short samples and non-perfect patterns are exactly where
/// UTF-8-with-NULs bytes are indistinguishable from UTF-16, so loaded
/// buffers surface the flag (`LoadMetadata::encoding_low_confidence`)
/// for the shell to warn or retry as UTF-8.
fn heuristic_utf16(sample: &[u8]) -> Option<HeuristicMatch> {
    let pairs = (sample.len() / 2).min(1024);
    if pairs < 2 {
        return None;
    }
    let mut le_zeros = 0usize; // NUL in the odd (high) byte -> little-endian
    let mut be_zeros = 0usize; // NUL in the even (high) byte -> big-endian
    let mut le_hits = 0usize; // odd == 0 && even != 0
    let mut be_hits = 0usize; // even == 0 && odd != 0
    for i in 0..pairs {
        let even = sample[2 * i];
        let odd = sample[2 * i + 1];
        if odd == 0 {
            le_zeros += 1;
            if even != 0 {
                le_hits += 1;
            }
        }
        if even == 0 {
            be_zeros += 1;
            if odd != 0 {
                be_hits += 1;
            }
        }
    }
    /// Classify one byte order; `Some(low_confidence)` on a match.
    fn direction(pairs: usize, zeros: usize, opposite_zeros: usize, hits: usize) -> Option<bool> {
        let perfect = hits == pairs;
        if perfect {
            Some(pairs < 16)
        } else if pairs >= 4 && zeros * 2 >= pairs && zeros > opposite_zeros && hits > 0 {
            Some(true)
        } else {
            None
        }
    }
    // Both orders perfect is impossible for pairs >= 1 (it would require
    // every byte to be both NUL and non-NUL), and both orders strong is
    // impossible under the strict `zeros > opposite_zeros` comparison.
    direction(pairs, le_zeros, be_zeros, le_hits)
        .map(|low_confidence| HeuristicMatch {
            encoding: Encoding::Utf16Le,
            low_confidence,
        })
        .or_else(|| {
            direction(pairs, be_zeros, le_zeros, be_hits).map(|low_confidence| HeuristicMatch {
                encoding: Encoding::Utf16Be,
                low_confidence,
            })
        })
}

/// Which regions of a large file get syntax highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HighlightScope {
    /// Highlight the whole buffer.
    Full,
    /// Highlight only the viewport (plus margin); everything else is plain.
    ViewportOnly,
}

/// Feature degradation policy for a buffer of a given size.
///
/// Large files trade expensive features for a responsive first paint and
/// bounded memory: no soft wrap (line layout is O(file)), viewport-only
/// highlighting (parsing a 100 MB file up front blows the frame budget),
/// and no LSP by default (a language server would index the whole file).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FeaturePolicy {
    /// Whether long lines are soft-wrapped.
    pub soft_wrap: bool,
    /// How much of the buffer is syntax-highlighted.
    pub highlight_scope: HighlightScope,
    /// Whether a language server is attached by default.
    pub lsp_enabled_by_default: bool,
}

/// Large-file mode: files at or over `threshold_bytes` get the degraded
/// [`FeaturePolicy`].
///
/// ```
/// use kestrel_buffer::{FeaturePolicy, HighlightScope, LargeFileMode};
/// let mode = LargeFileMode::new(1024);
/// assert!(!mode.is_large(1023));
/// assert!(mode.is_large(1024));
/// assert_eq!(mode.policy(1024).highlight_scope, HighlightScope::ViewportOnly);
/// assert!(mode.policy(0).lsp_enabled_by_default);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LargeFileMode {
    /// Size in bytes at or above which a file counts as large.
    pub threshold_bytes: u64,
}

impl Default for LargeFileMode {
    fn default() -> Self {
        Self {
            threshold_bytes: DEFAULT_LARGE_FILE_THRESHOLD_BYTES,
        }
    }
}

impl LargeFileMode {
    /// Creates a mode with the given threshold in bytes.
    pub fn new(threshold_bytes: u64) -> Self {
        Self { threshold_bytes }
    }

    /// Whether a file of `byte_len` bytes opens in large-file mode.
    pub fn is_large(&self, byte_len: u64) -> bool {
        byte_len >= self.threshold_bytes
    }

    /// Feature policy for a file of `byte_len` bytes.
    pub fn policy(&self, byte_len: u64) -> FeaturePolicy {
        if self.is_large(byte_len) {
            FeaturePolicy {
                soft_wrap: false,
                highlight_scope: HighlightScope::ViewportOnly,
                lsp_enabled_by_default: false,
            }
        } else {
            FeaturePolicy {
                soft_wrap: true,
                highlight_scope: HighlightScope::Full,
                lsp_enabled_by_default: true,
            }
        }
    }
}

/// Options controlling [`Buffer::load`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadOptions {
    /// Raw bytes read per chunk. `0` means [`DEFAULT_CHUNK_SIZE`]; values
    /// are capped at 1 MiB. Smaller values paint sooner but decode with
    /// slightly more overhead.
    pub chunk_size: usize,
    /// Large-file classification applied to the loaded file.
    pub large_file_mode: LargeFileMode,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
            large_file_mode: LargeFileMode::default(),
        }
    }
}

impl LoadOptions {
    fn effective_chunk_size(&self) -> usize {
        if self.chunk_size == 0 {
            DEFAULT_CHUNK_SIZE
        } else {
            self.chunk_size.min(MAX_CHUNK_SIZE)
        }
    }
}

/// Metadata describing how a [`Buffer`]'s text was loaded.
///
/// For buffers built with [`Buffer::from_text`] this describes the text
/// itself (UTF-8, no BOM, detected line endings); for loaded buffers it
/// describes the source file. All fields are plain data: the shell reads
/// them to pick encodings on save and feature policy on open.
///
/// Most fields are load-time facts about the source (`encoding`,
/// `had_bom`, `source_bytes`, …) and do not change as the buffer is
/// edited; `line_ending_counts` is the exception — it always describes
/// the buffer's *current* text, maintained incrementally by every edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadMetadata {
    /// Encoding the source was decoded from.
    pub encoding: Encoding,
    /// Whether the source started with a BOM (stripped from the rope,
    /// restored by [`Buffer::write_to`]).
    pub had_bom: bool,
    /// Whether the encoding was chosen by the BOM-less UTF-16 heuristic
    /// on weak evidence (short sample or imperfect NUL pattern), where
    /// the same bytes could be UTF-8 with NULs. Always `false` for BOM
    /// detections, plain UTF-8, and `from_text` buffers. The shell can
    /// warn and offer a retry as UTF-8 when this is set.
    pub encoding_low_confidence: bool,
    /// Line ending counts over the buffer's current text (live: every
    /// edit adjusts them, see the struct docs).
    pub line_ending_counts: LineEndingCounts,
    /// U+FFFD substitutions made for invalid input bytes.
    pub replacement_count: usize,
    /// Size of the source file in bytes (for `from_text`, the text length).
    pub source_bytes: u64,
    /// Threshold that `is_large_file` was classified against.
    pub large_file_threshold_bytes: u64,
    /// Whether the source met the large-file threshold at load time.
    pub is_large_file: bool,
    /// Whether the source looks like binary data rather than text
    /// (issue #508): a NUL byte anywhere in the raw stream, git's
    /// rule. UTF-16/UTF-32 sources are exempt — their NULs are structural —
    /// so a UTF-16 file is never flagged here however many NUL
    /// *characters* it contains. Latin-1/Windows-1252 text has no
    /// NULs and is *not* flagged; it surfaces via
    /// `replacement_count` instead. The shell should warn (or
    /// refuse) before an edit+save bakes lossy U+FFFD replacements
    /// into a binary file.
    pub is_binary: bool,
}

impl Default for LoadMetadata {
    fn default() -> Self {
        Self {
            encoding: Encoding::Utf8,
            had_bom: false,
            encoding_low_confidence: false,
            line_ending_counts: LineEndingCounts::default(),
            replacement_count: 0,
            source_bytes: 0,
            large_file_threshold_bytes: DEFAULT_LARGE_FILE_THRESHOLD_BYTES,
            is_large_file: false,
            is_binary: false,
        }
    }
}

impl LoadMetadata {
    /// Metadata for a buffer created directly from text.
    pub(crate) fn for_str(text: &str) -> Self {
        let mut meta = Self::default();
        meta.line_ending_counts = count_line_endings(text);
        meta.source_bytes = text.len() as u64;
        meta.is_large_file = meta.source_bytes >= meta.large_file_threshold_bytes;
        // Same git rule as the streaming loader (issue #508): for
        // UTF-8 text a NUL byte is a NUL character.
        meta.is_binary = text.as_bytes().contains(&0);
        meta
    }

    /// Detected line ending style.
    pub fn line_ending(&self) -> LineEnding {
        self.line_ending_counts.classify()
    }

    /// Whether any invalid input bytes were replaced during loading.
    pub fn had_invalid_bytes(&self) -> bool {
        self.replacement_count > 0
    }

    /// Large-file mode this buffer was classified with.
    pub fn large_file_mode(&self) -> LargeFileMode {
        LargeFileMode::new(self.large_file_threshold_bytes)
    }

    /// Feature policy implied by this buffer's size classification.
    pub fn feature_policy(&self) -> FeaturePolicy {
        self.large_file_mode().policy(self.source_bytes)
    }
}

/// Progress snapshot passed to load callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadProgress {
    /// Raw source bytes consumed so far (including any BOM).
    pub bytes_read: u64,
    /// Characters decoded into the buffer so far.
    pub chars_loaded: usize,
}

/// Error returned by [`Buffer::load`] and friends when the reader fails.
///
/// Invalid *content* is never an error (it is replaced and flagged); only
/// I/O failures are. On error the partially-loaded buffer is dropped, but
/// progress callbacks already fired may have painted earlier viewports.
#[derive(Debug)]
pub struct LoadError {
    kind: io::ErrorKind,
    message: String,
}

impl LoadError {
    /// Category of the underlying I/O failure.
    pub fn kind(&self) -> io::ErrorKind {
        self.kind
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "failed to load buffer: {}", self.message)
    }
}

impl std::error::Error for LoadError {}

impl From<io::Error> for LoadError {
    fn from(err: io::Error) -> Self {
        Self {
            kind: err.kind(),
            message: err.to_string(),
        }
    }
}

/// Incremental line-ending counter that tolerates CRLF pairs split across
/// chunks (a trailing CR is held until the next char decides its style).
#[derive(Debug, Default)]
struct LineCounter {
    counts: LineEndingCounts,
    pending_cr: bool,
}

impl LineCounter {
    fn observe(&mut self, text: &str) {
        // Byte loop, not a char loop: text here is always valid UTF-8
        // (it comes from the decoder, or from a &str), and CR/LF bytes
        // can never appear inside a multi-byte sequence, so counting
        // bytes is equivalent — and much cheaper than decoding every
        // char a second time. This runs over the whole file on load.
        for b in text.as_bytes() {
            match b {
                b'\r' => {
                    if self.pending_cr {
                        self.counts.cr += 1;
                    }
                    self.pending_cr = true;
                }
                b'\n' => {
                    if self.pending_cr {
                        self.counts.crlf += 1;
                        self.pending_cr = false;
                    } else {
                        self.counts.lf += 1;
                    }
                }
                _ => {
                    if self.pending_cr {
                        self.counts.cr += 1;
                        self.pending_cr = false;
                    }
                }
            }
        }
    }

    fn finish(&mut self) -> LineEndingCounts {
        if self.pending_cr {
            self.counts.cr += 1;
            self.pending_cr = false;
        }
        self.counts
    }
}

pub(crate) fn count_line_endings(text: &str) -> LineEndingCounts {
    let mut counter = LineCounter::default();
    counter.observe(text);
    counter.finish()
}

/// Incremental UTF-8 decoder: holds back an incomplete multi-byte sequence
/// at a chunk boundary and lossily replaces invalid bytes.
#[derive(Debug, Default)]
struct Utf8Decoder {
    carry: Vec<u8>,
}

impl Utf8Decoder {
    fn decode(&mut self, bytes: &[u8], out: &mut String, replacements: &mut usize, eof: bool) {
        // Fast path (the overwhelmingly common case: a full chunk of
        // valid UTF-8 and nothing carried over): validate and append
        // in place instead of copying the chunk into a scratch Vec
        // first. Only an incomplete sequence at the very end (or a
        // carried prefix) needs the copying path below.
        if self.carry.is_empty() {
            let mut input = bytes;
            loop {
                match std::str::from_utf8(input) {
                    Ok(valid) => {
                        out.push_str(valid);
                        return;
                    }
                    Err(err) => {
                        let valid_up_to = err.valid_up_to();
                        if valid_up_to > 0 {
                            if let Ok(valid) = std::str::from_utf8(&input[..valid_up_to]) {
                                out.push_str(valid);
                            }
                        }
                        match err.error_len() {
                            Some(len) => {
                                out.push(REPLACEMENT);
                                *replacements += 1;
                                input = &input[valid_up_to + len..];
                                if input.is_empty() {
                                    return;
                                }
                            }
                            None => {
                                // Incomplete sequence at the end.
                                if eof {
                                    if valid_up_to < input.len() {
                                        out.push(REPLACEMENT);
                                        *replacements += 1;
                                    }
                                } else {
                                    self.carry.extend_from_slice(&input[valid_up_to..]);
                                }
                                return;
                            }
                        }
                    }
                }
            }
        }
        let mut buf = Vec::with_capacity(self.carry.len() + bytes.len());
        buf.extend_from_slice(&self.carry);
        buf.extend_from_slice(bytes);
        self.carry.clear();
        let mut start = 0;
        while start < buf.len() {
            match std::str::from_utf8(&buf[start..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    start = buf.len();
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) = std::str::from_utf8(&buf[start..start + valid_up_to]) {
                            out.push_str(valid);
                        }
                        start += valid_up_to;
                    }
                    match err.error_len() {
                        Some(len) => {
                            out.push(REPLACEMENT);
                            *replacements += 1;
                            start += len;
                        }
                        None => {
                            // Incomplete sequence at the end of the buffer.
                            if eof {
                                if start < buf.len() {
                                    out.push(REPLACEMENT);
                                    *replacements += 1;
                                }
                            } else {
                                self.carry.extend_from_slice(&buf[start..]);
                            }
                            start = buf.len();
                        }
                    }
                }
            }
        }
    }
}

/// Incremental UTF-16 decoder: holds back a trailing odd byte and a
/// trailing high surrogate so pairs split across chunks still decode, and
/// lossily replaces unpaired surrogates and stray bytes.
#[derive(Debug)]
struct Utf16Decoder {
    big_endian: bool,
    carry_byte: Option<u8>,
    pending_high: Option<u16>,
}

impl Utf16Decoder {
    fn new(big_endian: bool) -> Self {
        Self {
            big_endian,
            carry_byte: None,
            pending_high: None,
        }
    }

    // chunks_exact is used instead of as_chunks so older toolchains
    // (pre-1.88) still build; the lint only exists on newer clippy.
    #[allow(unknown_lints, clippy::chunks_exact_to_as_chunks)]
    fn decode(&mut self, bytes: &[u8], out: &mut String, replacements: &mut usize, eof: bool) {
        let mut buf = Vec::with_capacity(bytes.len() + 1);
        if let Some(b) = self.carry_byte.take() {
            buf.push(b);
        }
        buf.extend_from_slice(bytes);
        let mut trailing_invalid = false;
        if buf.len() % 2 == 1 {
            let last = *buf.last().expect("odd length is non-empty");
            buf.pop();
            if eof {
                trailing_invalid = true;
            } else {
                self.carry_byte = Some(last);
            }
        }
        let mut units: Vec<u16> = buf
            .chunks_exact(2)
            .map(|p| {
                if self.big_endian {
                    u16::from_be_bytes([p[0], p[1]])
                } else {
                    u16::from_le_bytes([p[0], p[1]])
                }
            })
            .collect();
        if let Some(high) = self.pending_high.take() {
            units.insert(0, high);
        }
        if !eof {
            if let Some(&last) = units.last() {
                if (0xD800..0xDC00).contains(&last) {
                    units.pop();
                    self.pending_high = Some(last);
                }
            }
        }
        for result in char::decode_utf16(units) {
            match result {
                Ok(c) => out.push(c),
                Err(_) => {
                    out.push(REPLACEMENT);
                    *replacements += 1;
                }
            }
        }
        if trailing_invalid {
            out.push(REPLACEMENT);
            *replacements += 1;
        }
    }
}

/// Incremental UTF-32 decoder (issue #679): holds back a trailing
/// partial unit (1–3 bytes) so code points split across chunks still
/// decode, and lossily replaces invalid scalar values (surrogates,
/// values past U+10FFFF) and stray trailing bytes at EOF.
#[derive(Debug)]
struct Utf32Decoder {
    big_endian: bool,
    carry: Vec<u8>,
}

impl Utf32Decoder {
    fn new(big_endian: bool) -> Self {
        Self {
            big_endian,
            carry: Vec::new(),
        }
    }

    #[allow(unknown_lints, clippy::chunks_exact_to_as_chunks)]
    fn decode(&mut self, bytes: &[u8], out: &mut String, replacements: &mut usize, eof: bool) {
        let mut buf = Vec::with_capacity(self.carry.len() + bytes.len());
        buf.extend_from_slice(&self.carry);
        buf.extend_from_slice(bytes);
        self.carry.clear();
        let mut units = buf.chunks_exact(4);
        for unit in &mut units {
            let cp = if self.big_endian {
                u32::from_be_bytes([unit[0], unit[1], unit[2], unit[3]])
            } else {
                u32::from_le_bytes([unit[0], unit[1], unit[2], unit[3]])
            };
            match char::from_u32(cp) {
                Some(c) => out.push(c),
                None => {
                    out.push(REPLACEMENT);
                    *replacements += 1;
                }
            }
        }
        let remainder = units.remainder();
        if !remainder.is_empty() {
            if eof {
                out.push(REPLACEMENT);
                *replacements += 1;
            } else {
                self.carry.extend_from_slice(remainder);
            }
        }
    }
}

enum Decoder {
    Utf8(Utf8Decoder),
    Utf16(Utf16Decoder),
    Utf32(Utf32Decoder),
}

impl Decoder {
    fn decode(&mut self, bytes: &[u8], out: &mut String, replacements: &mut usize, eof: bool) {
        match self {
            Decoder::Utf8(d) => d.decode(bytes, out, replacements, eof),
            Decoder::Utf16(d) => d.decode(bytes, out, replacements, eof),
            Decoder::Utf32(d) => d.decode(bytes, out, replacements, eof),
        }
    }
}

impl Buffer {
    /// Streams "reader" into a new buffer in chunks.
    ///
    /// ```
    /// use kestrel_buffer::Buffer;
    /// let buf = Buffer::load("hello\nworld".as_bytes()).unwrap();
    /// assert_eq!(buf.line_count(), 2);
    /// ```
    pub fn load<R: Read>(reader: R) -> Result<Self, LoadError> {
        Self::load_with_options(reader, &LoadOptions::default())
    }

    /// Streams "reader" into a new buffer with explicit options.
    pub fn load_with_options<R: Read>(reader: R, options: &LoadOptions) -> Result<Self, LoadError> {
        Self::load_with_progress(reader, options, |_, _| {})
    }

    /// Streams "reader" into a new buffer, calling `on_progress` after
    /// every chunk with a [`LoadProgress`] snapshot and the
    /// partially-loaded buffer.
    ///
    /// The callback is invoked at least once (even for an empty file), and
    /// the first invocation carries the first viewport's worth of text, so
    /// callers can paint before the full load completes. The buffer passed
    /// to the callback is only valid for the duration of the call — clone
    /// it (a cheap rope clone) if it must outlive the callback. Its
    /// [`Buffer::version`] stays 0 throughout loading, and loading only
    /// ever appends, so the already-loaded prefix never changes under a
    /// snapshot. Anchors should only be taken from the finished buffer:
    /// later chunks append past an anchor taken mid-load at the
    /// then-current end of the text.
    ///
    /// Peak memory is the rope plus one chunk: decoding never holds more
    /// than a couple of chunks of raw or decoded text at a time.
    pub fn load_with_progress<R: Read, F: FnMut(&LoadProgress, &Buffer)>(
        reader: R,
        options: &LoadOptions,
        mut on_progress: F,
    ) -> Result<Self, LoadError> {
        let chunk_size = options.effective_chunk_size();
        let mut reader = reader;
        let mut buffer = Buffer::new();
        let mut scratch = vec![0u8; chunk_size];

        // Phase 1: accumulate a sample so encoding detection (BOM split
        // across reads, UTF-16 heuristic) sees enough bytes.
        let mut sample: Vec<u8> = Vec::with_capacity(SAMPLE_SIZE);
        let mut eof = false;
        while sample.len() < SAMPLE_SIZE && !eof {
            let want = chunk_size.min(SAMPLE_SIZE - sample.len());
            let n = reader.read(&mut scratch[..want])?;
            if n == 0 {
                eof = true;
            } else {
                sample.extend_from_slice(&scratch[..n]);
            }
        }

        let (encoding, bom_len, low_confidence) = detect_encoding_and_bom(&sample);
        buffer.meta.encoding = encoding;
        buffer.meta.had_bom = bom_len > 0;
        buffer.meta.encoding_low_confidence = low_confidence;
        let mut decoder = match encoding {
            Encoding::Utf8 => Decoder::Utf8(Utf8Decoder::default()),
            Encoding::Utf16Le => Decoder::Utf16(Utf16Decoder::new(false)),
            Encoding::Utf16Be => Decoder::Utf16(Utf16Decoder::new(true)),
            Encoding::Utf32Le => Decoder::Utf32(Utf32Decoder::new(false)),
            Encoding::Utf32Be => Decoder::Utf32(Utf32Decoder::new(true)),
        };

        let mut counter = LineCounter::default();
        let mut replacements = 0usize;
        // Binary detection (issue #508), git's rule: a NUL byte
        // anywhere in the stream. Only UTF-8 sources are scanned —
        // in UTF-16 encodings NULs are structural, and a decoded
        // '\0' char there is legitimate text content. Scanning the
        // decoded text (not just the sample) catches NULs past the
        // detection window; for UTF-8 a raw NUL byte decodes to
        // exactly one '\0' char.
        let mut saw_nul = false;
        let mut text = String::new();
        let mut bytes_read = 0u64;

        // Phase 2: decode the sample (minus BOM), then stream the rest.
        decoder.decode(&sample[bom_len..], &mut text, &mut replacements, eof);
        if encoding == Encoding::Utf8 && text.contains('\0') {
            saw_nul = true;
        }
        bytes_read += sample.len() as u64;
        append_decoded(&mut buffer, &text, &mut counter);
        on_progress(
            &LoadProgress {
                bytes_read,
                chars_loaded: buffer.len_chars(),
            },
            &buffer,
        );

        while !eof {
            let n = reader.read(&mut scratch)?;
            if n == 0 {
                text.clear();
                decoder.decode(&[], &mut text, &mut replacements, true);
                if encoding == Encoding::Utf8 && text.contains('\0') {
                    saw_nul = true;
                }
                let before = buffer.len_chars();
                append_decoded(&mut buffer, &text, &mut counter);
                if buffer.len_chars() != before {
                    on_progress(
                        &LoadProgress {
                            bytes_read,
                            chars_loaded: buffer.len_chars(),
                        },
                        &buffer,
                    );
                }
                eof = true;
            } else {
                text.clear();
                decoder.decode(&scratch[..n], &mut text, &mut replacements, false);
                if encoding == Encoding::Utf8 && text.contains('\0') {
                    saw_nul = true;
                }
                bytes_read += n as u64;
                append_decoded(&mut buffer, &text, &mut counter);
                on_progress(
                    &LoadProgress {
                        bytes_read,
                        chars_loaded: buffer.len_chars(),
                    },
                    &buffer,
                );
            }
        }

        buffer.meta.line_ending_counts = counter.finish();
        buffer.meta.replacement_count = replacements;
        buffer.meta.is_binary = saw_nul;
        buffer.meta.source_bytes = bytes_read;
        buffer.meta.large_file_threshold_bytes = options.large_file_mode.threshold_bytes;
        buffer.meta.is_large_file = options.large_file_mode.is_large(bytes_read);
        Ok(buffer)
    }

    /// Metadata describing how this buffer was loaded.
    pub fn load_metadata(&self) -> LoadMetadata {
        self.meta
    }

    /// Encoding this buffer's text is saved in by [`Buffer::write_to`].
    pub fn encoding(&self) -> Encoding {
        self.meta.encoding
    }

    /// Line ending style of the buffer's current text. Counts are
    /// detected at load and maintained live by every edit, so this
    /// reflects pasted/inserted breaks too, not only the source file's.
    pub fn line_ending(&self) -> LineEnding {
        self.meta.line_ending()
    }

    /// Whether this buffer was classified as a large file at load time.
    /// See [`LargeFileMode`] for the feature policy that follows.
    pub fn is_large_file(&self) -> bool {
        self.meta.is_large_file
    }

    /// [`LargeFileMode`] this buffer was classified with at load time.
    pub fn large_file_mode(&self) -> LargeFileMode {
        self.meta.large_file_mode()
    }

    /// Feature policy for this buffer (soft wrap, highlight scope, LSP
    /// default) implied by its large-file classification.
    pub fn feature_policy(&self) -> FeaturePolicy {
        self.meta.feature_policy()
    }

    /// Serializes the buffer in its detected encoding, restoring the BOM
    /// and line endings exactly as loaded.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.meta.source_bytes as usize);
        self.write_to(&mut out)
            .expect("writing to a Vec cannot fail");
        out
    }

    /// Writes the buffer to "writer" in its detected encoding, preserving
    /// line endings and BOM as loaded. See [`Buffer::to_bytes`].
    pub fn write_to<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        if self.meta.had_bom {
            writer.write_all(self.meta.encoding.bom())?;
        }
        match self.meta.encoding {
            Encoding::Utf8 => {
                for chunk in self.rope.chunks() {
                    writer.write_all(chunk.as_bytes())?;
                }
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                // Issue #454: encode into a reusable scratch buffer and
                // flush at 8 KiB instead of one `write_all` per char
                // (a syscall per char for streaming writers; ~50M tiny
                // writes for a 100 MB UTF-16 file). The flush check runs
                // between chars, so a surrogate pair is never split
                // across writes, and the output bytes are unchanged.
                const FLUSH_AT: usize = 8192;
                let big_endian = self.meta.encoding == Encoding::Utf16Be;
                let mut scratch: Vec<u8> = Vec::with_capacity(FLUSH_AT + 4);
                for chunk in self.rope.chunks() {
                    for c in chunk.chars() {
                        let mut pair = [0u16; 2];
                        let len = c.len_utf16();
                        c.encode_utf16(&mut pair);
                        for &unit in &pair[..len] {
                            let bytes = if big_endian {
                                unit.to_be_bytes()
                            } else {
                                unit.to_le_bytes()
                            };
                            scratch.extend_from_slice(&bytes);
                        }
                        if scratch.len() >= FLUSH_AT {
                            writer.write_all(&scratch)?;
                            scratch.clear();
                        }
                    }
                }
                if !scratch.is_empty() {
                    writer.write_all(&scratch)?;
                }
            }
            Encoding::Utf32Le | Encoding::Utf32Be => {
                // Same batched-scratch shape as UTF-16 (issue #454):
                // one 4-byte unit per char, flushed at 8 KiB.
                const FLUSH_AT: usize = 8192;
                let big_endian = self.meta.encoding == Encoding::Utf32Be;
                let mut scratch: Vec<u8> = Vec::with_capacity(FLUSH_AT + 4);
                for chunk in self.rope.chunks() {
                    for c in chunk.chars() {
                        let bytes = if big_endian {
                            (c as u32).to_be_bytes()
                        } else {
                            (c as u32).to_le_bytes()
                        };
                        scratch.extend_from_slice(&bytes);
                        if scratch.len() >= FLUSH_AT {
                            writer.write_all(&scratch)?;
                            scratch.clear();
                        }
                    }
                }
                if !scratch.is_empty() {
                    writer.write_all(&scratch)?;
                }
            }
        }
        Ok(())
    }
}

fn append_decoded(buffer: &mut Buffer, text: &str, counter: &mut LineCounter) {
    if text.is_empty() {
        return;
    }
    counter.observe(text);
    let at = buffer.rope.len_chars();
    buffer.rope.insert(at, text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::mem;

    fn load_bytes(bytes: &[u8]) -> Buffer {
        Buffer::load(Cursor::new(bytes)).unwrap()
    }

    fn utf16_bytes(text: &str, big_endian: bool, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if bom {
            let bom: &[u8] = if big_endian {
                Encoding::Utf16Be.bom()
            } else {
                Encoding::Utf16Le.bom()
            };
            out.extend_from_slice(bom);
        }
        for unit in text.encode_utf16() {
            out.extend_from_slice(&if big_endian {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            });
        }
        out
    }

    fn utf32_bytes(text: &str, big_endian: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(if big_endian {
            Encoding::Utf32Be.bom()
        } else {
            Encoding::Utf32Le.bom()
        });
        for c in text.chars() {
            out.extend_from_slice(&if big_endian {
                (c as u32).to_be_bytes()
            } else {
                (c as u32).to_le_bytes()
            });
        }
        out
    }

    /// Reader that returns at most `step` bytes per call, exercising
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

    /// Reader that serves `before_fail` bytes and then errors.
    struct FailingReader<'a> {
        data: &'a [u8],
        pos: usize,
        before_fail: usize,
    }

    impl Read for FailingReader<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.before_fail {
                return Err(io::Error::other("boom"));
            }
            let n = (self.before_fail - self.pos).min(out.len());
            let n = n.min(self.data.len() - self.pos);
            out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn utf8_plain_and_metadata() {
        let b = load_bytes("héllo\nworld\n".as_bytes());
        assert_eq!(b.text(), "héllo\nworld\n");
        assert_eq!(b.encoding(), Encoding::Utf8);
        assert!(!b.load_metadata().had_bom);
        assert_eq!(b.line_ending(), LineEnding::Lf);
        assert_eq!(b.load_metadata().source_bytes, 13);
        assert!(!b.is_large_file());
        assert_eq!(b.to_bytes(), "héllo\nworld\n".as_bytes());
    }

    #[test]
    fn utf8_bom_stripped_flagged_and_roundtrip() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"hello\r\n");
        let b = load_bytes(&bytes);
        assert_eq!(b.text(), "hello\r\n");
        assert!(b.load_metadata().had_bom);
        assert_eq!(b.line_ending(), LineEnding::Crlf);
        assert_eq!(b.to_bytes(), bytes);
    }

    #[test]
    fn utf8_invalid_bytes_replaced_and_flagged() {
        let b = load_bytes(&[b'a', 0xFF, b'b', 0xC3, b'c', b'\n']);
        assert_eq!(b.text(), "a\u{FFFD}b\u{FFFD}c\n");
        let meta = b.load_metadata();
        assert!(meta.had_invalid_bytes());
        assert_eq!(meta.replacement_count, 2);
        // Valid inputs are never flagged, even when they contain the
        // replacement character itself.
        let ok = load_bytes("a\u{FFFD}b".as_bytes());
        assert!(!ok.load_metadata().had_invalid_bytes());
        assert_eq!(ok.text(), "a\u{FFFD}b");
    }

    #[test]
    fn binary_detection_flags_nul_bytes_in_utf8() {
        // PNG-ish blob: NULs inside → binary (issue #508).
        let mut bin = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bin.extend_from_slice(b"IHDR\0\0\0\x0d");
        let b = load_bytes(&bin);
        assert!(b.load_metadata().is_binary);

        // Plain text and empty input are not binary.
        assert!(!load_bytes(b"hello\nworld\n").load_metadata().is_binary);
        assert!(!load_bytes(b"").load_metadata().is_binary);

        // A NUL past the 2 KiB encoding sample is still caught: the
        // scan covers the whole stream, not just the sample.
        let mut late = vec![b'a'; SAMPLE_SIZE + 128];
        late.push(0);
        late.extend_from_slice(b"tail");
        assert!(load_bytes(&late).load_metadata().is_binary);

        // Invalid bytes without NULs (Latin-1 text) are lossy but
        // not "binary" by the git rule — replacement_count is the
        // signal there, so the two flags stay distinct.
        let latin1: &[u8] = b"caf\xe9 au lait\n";
        let b = load_bytes(latin1);
        assert!(!b.load_metadata().is_binary);
        assert!(b.load_metadata().had_invalid_bytes());
    }

    #[test]
    fn binary_detection_exempts_utf16_and_covers_from_text() {
        // UTF-16LE+BOM is full of structural NUL bytes — never binary.
        let bytes = utf16_bytes("héllo\r\n😀\n", false, true);
        assert!(bytes.contains(&0), "fixture must contain NULs");
        assert!(!load_bytes(&bytes).load_metadata().is_binary);
        let bytes_be = utf16_bytes("héllo\r\n😀\n", true, true);
        assert!(!load_bytes(&bytes_be).load_metadata().is_binary);

        // from_text applies the same rule over the text.
        assert!(Buffer::from_text("a\0b").load_metadata().is_binary);
        assert!(!Buffer::from_text("plain\n").load_metadata().is_binary);
    }

    #[test]
    fn utf8_incomplete_sequence_at_eof_replaced() {
        let b = load_bytes(&[b'a', 0xE2, 0x82]); // truncated '€'
        assert_eq!(b.text(), "a\u{FFFD}");
        assert!(b.load_metadata().had_invalid_bytes());
    }

    #[test]
    fn utf8_decoder_handles_split_multibyte_and_invalid() {
        let mut d = Utf8Decoder::default();
        let mut out = String::new();
        let mut repl = 0;
        d.decode(&[b'a', 0xC3], &mut out, &mut repl, false); // 'é' split
        assert_eq!(out, "a");
        d.decode(&[0xA9, 0xFF, b'b'], &mut out, &mut repl, false);
        assert_eq!(out, "aé\u{FFFD}b");
        assert_eq!(repl, 1);
        d.decode(&[0xE2, 0x82], &mut out, &mut repl, false);
        d.decode(&[], &mut out, &mut repl, true); // flush truncated seq
        assert_eq!(out, "aé\u{FFFD}b\u{FFFD}");
        assert_eq!(repl, 2);
    }

    #[test]
    fn utf16_decoder_handles_split_units_and_surrogates() {
        // "é😀" in UTF-16LE, fed one byte at a time after the first byte.
        let bytes = utf16_bytes("é😀x", false, false);
        let mut d = Utf16Decoder::new(false);
        let mut out = String::new();
        let mut repl = 0;
        d.decode(&bytes[..1], &mut out, &mut repl, false);
        for i in 1..bytes.len() {
            d.decode(&bytes[i..i + 1], &mut out, &mut repl, false);
        }
        d.decode(&[], &mut out, &mut repl, true);
        assert_eq!(out, "é😀x");
        assert_eq!(repl, 0);
    }

    #[test]
    fn utf16_bom_le_and_be_decode_and_roundtrip() {
        for big_endian in [false, true] {
            let bytes = utf16_bytes("héllo\r\n😀\n", big_endian, true);
            let b = load_bytes(&bytes);
            assert_eq!(b.text(), "héllo\r\n😀\n");
            assert_eq!(
                b.encoding(),
                if big_endian {
                    Encoding::Utf16Be
                } else {
                    Encoding::Utf16Le
                }
            );
            assert!(b.load_metadata().had_bom);
            assert_eq!(b.line_ending(), LineEnding::Mixed);
            assert_eq!(b.to_bytes(), bytes);
        }
    }

    /// Writer that counts `write_all` calls (each call here is fully
    /// consumed by one `write`), proving UTF-16 output is batched
    /// rather than one syscall per char (issue #454).
    struct CountingWriter {
        buf: Vec<u8>,
        writes: usize,
    }

    impl Write for CountingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Writer that fails on the `fail_on`-th `write` call.
    struct FailAfterWriter {
        writes: usize,
        fail_on: usize,
    }

    impl Write for FailAfterWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            if self.writes >= self.fail_on {
                return Err(io::Error::other("boom"));
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn utf16_write_to_mixed_scripts_byte_identical_le_and_be() {
        // ASCII + BMP + astral (surrogate pairs) + CRLF, both endians.
        let text = "plain ASCII\téÿĀā 中文日本語 😀𐍈𝄞 𠀀\r\nsecond line\n";
        for big_endian in [false, true] {
            let expected = utf16_bytes(text, big_endian, true);
            let b = load_bytes(&expected);
            assert_eq!(b.text(), text, "big_endian={big_endian}");
            assert_eq!(b.to_bytes(), expected, "big_endian={big_endian}");
            let mut written = Vec::new();
            b.write_to(&mut written).unwrap();
            assert_eq!(written, expected, "big_endian={big_endian}");
        }
    }

    #[test]
    fn utf16_write_to_batches_writes_at_8kib() {
        // ~50k chars / ~110 KiB of UTF-16: the old per-char path made
        // one write per char; the batched path flushes at 8 KiB.
        let pattern = "aé中😀b";
        let mut text = String::new();
        while text.chars().count() < 50_000 {
            text.push_str(pattern);
        }
        for big_endian in [false, true] {
            let expected = utf16_bytes(&text, big_endian, true);
            let b = load_bytes(&expected);
            let mut writer = CountingWriter {
                buf: Vec::new(),
                writes: 0,
            };
            b.write_to(&mut writer).unwrap();
            assert_eq!(writer.buf, expected, "big_endian={big_endian}");
            // BOM + 8 KiB flushes + final partial flush, and nothing
            // remotely near one write per char.
            let max_writes = expected.len() / 8192 + 3;
            assert!(
                writer.writes <= max_writes,
                "big_endian={big_endian}: {} writes for {} chars (max {max_writes})",
                writer.writes,
                text.chars().count()
            );
            assert!(writer.writes < text.chars().count() / 100);
        }
    }

    #[test]
    fn utf16_write_to_spans_flush_boundaries_with_astral_text() {
        // Astral-heavy text sized to cross several 8 KiB flushes, so
        // surrogate pairs land around flush boundaries in both
        // endiannesses; output must stay byte-identical and reload to
        // the same text.
        let text = "😀é中a".repeat(3000);
        for big_endian in [false, true] {
            let expected = utf16_bytes(&text, big_endian, true);
            assert!(expected.len() > 3 * 8192);
            let b = load_bytes(&expected);
            assert_eq!(b.text(), text, "big_endian={big_endian}");
            assert_eq!(b.to_bytes(), expected, "big_endian={big_endian}");
            let reloaded = load_bytes(&b.to_bytes());
            assert_eq!(reloaded.text(), text, "big_endian={big_endian}");
        }
    }

    #[test]
    fn utf16_write_to_propagates_writer_errors() {
        let text = "aé中😀b".repeat(5000);
        let bytes = utf16_bytes(&text, false, true);
        let b = load_bytes(&bytes);
        // BOM write succeeds, a later batched flush fails.
        let mut writer = FailAfterWriter {
            writes: 0,
            fail_on: 3,
        };
        assert!(b.write_to(&mut writer).is_err());
    }

    #[test]
    fn utf16_without_bom_detected_by_heuristic() {
        let text = "fn main() { println!(\"hi\"); }\n";
        for big_endian in [false, true] {
            let bytes = utf16_bytes(text, big_endian, false);
            let b = load_bytes(&bytes);
            assert_eq!(b.text(), text);
            assert!(!b.load_metadata().had_bom);
            assert_eq!(b.to_bytes(), bytes);
        }
    }

    #[test]
    fn utf16_unpaired_surrogate_and_odd_byte_replaced() {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend_from_slice(&0xD800u16.to_le_bytes()); // lone high
        bytes.extend_from_slice(&0x0061u16.to_le_bytes()); // 'a'
        bytes.push(0x61); // stray odd byte at EOF
        let b = load_bytes(&bytes);
        assert_eq!(b.text(), "\u{FFFD}a\u{FFFD}");
        assert_eq!(b.load_metadata().replacement_count, 2);
    }

    #[test]
    fn utf32_bom_le_and_be_decode_and_roundtrip() {
        // Regression (issue #679): UTF-32 BOMs were mis-detected as
        // UTF-16 (FF FE 00 00 starts with the UTF-16LE BOM), giving
        // interleaved-NUL text that silently transcoded on save.
        for big_endian in [false, true] {
            let bytes = utf32_bytes("héllo\r\n😀\n", big_endian);
            let b = load_bytes(&bytes);
            assert_eq!(b.text(), "héllo\r\n😀\n", "big_endian={big_endian}");
            assert_eq!(
                b.encoding(),
                if big_endian {
                    Encoding::Utf32Be
                } else {
                    Encoding::Utf32Le
                }
            );
            assert!(b.load_metadata().had_bom);
            assert!(!b.load_metadata().encoding_low_confidence);
            // Structural NULs: never binary, like UTF-16 (#508).
            assert!(!b.load_metadata().is_binary);
            assert_eq!(b.to_bytes(), bytes, "big_endian={big_endian}");
        }
        // BOM-only UTF-32 is empty text with the BOM preserved.
        for bom in [Encoding::Utf32Le.bom(), Encoding::Utf32Be.bom()] {
            let b = load_bytes(bom);
            assert!(b.is_empty());
            assert!(b.load_metadata().had_bom);
            assert_eq!(b.to_bytes(), bom.to_vec());
        }
    }

    #[test]
    fn utf32_bom_takes_precedence_over_utf16le_bom_plus_nul() {
        // FF FE 00 00 62 00 62 00: as UTF-16LE+BOM this would be a
        // NUL char + "bb"; the UTF-32LE reading wins (issue #679),
        // and 0x00620062 is not a scalar value, so it replaces.
        let bytes = [0xFF, 0xFE, 0x00, 0x00, 0x62, 0x00, 0x62, 0x00];
        let b = load_bytes(&bytes);
        assert_eq!(b.encoding(), Encoding::Utf32Le);
        assert_eq!(b.text(), "\u{FFFD}");
        assert_eq!(b.load_metadata().replacement_count, 1);
        assert_eq!(
            detect_encoding(&[0xFF, 0xFE, 0x00, 0x00]),
            Encoding::Utf32Le
        );
        assert_eq!(
            detect_encoding(&[0x00, 0x00, 0xFE, 0xFF]),
            Encoding::Utf32Be
        );
        // A genuine UTF-16LE BOM whose first unit is not NUL stays UTF-16.
        assert_eq!(detect_encoding(&[0xFF, 0xFE, b'a', 0]), Encoding::Utf16Le);
    }

    #[test]
    fn utf32_invalid_scalars_and_trailing_bytes_replaced() {
        let mut bytes = Encoding::Utf32Le.bom().to_vec();
        bytes.extend_from_slice(&0xD800u32.to_le_bytes()); // surrogate
        bytes.extend_from_slice(&0x0011_0000u32.to_le_bytes()); // past U+10FFFF
        bytes.extend_from_slice(&0x0061u32.to_le_bytes()); // 'a'
        bytes.extend_from_slice(&[0x62, 0x00]); // stray partial unit at EOF
        let b = load_bytes(&bytes);
        assert_eq!(b.text(), "\u{FFFD}\u{FFFD}a\u{FFFD}");
        assert_eq!(b.load_metadata().replacement_count, 3);
    }

    #[test]
    fn utf32_decoder_handles_split_units() {
        // Fed one byte at a time: units straddle every chunk edge.
        let bytes = utf32_bytes("é😀x", false)[4..].to_vec();
        let mut d = Utf32Decoder::new(false);
        let mut out = String::new();
        let mut repl = 0;
        for byte in &bytes {
            d.decode(&[*byte], &mut out, &mut repl, false);
        }
        d.decode(&[], &mut out, &mut repl, true);
        assert_eq!(out, "é😀x");
        assert_eq!(repl, 0);

        let bytes_be = utf32_bytes("é😀x", true)[4..].to_vec();
        let mut d = Utf32Decoder::new(true);
        let mut out = String::new();
        let mut repl = 0;
        for chunk in bytes_be.chunks(3) {
            d.decode(chunk, &mut out, &mut repl, false);
        }
        d.decode(&[], &mut out, &mut repl, true);
        assert_eq!(out, "é😀x");
        assert_eq!(repl, 0);
    }

    #[test]
    fn utf32_split_across_streamed_chunks_intact() {
        // A long UTF-32LE file (past the detection sample) loaded
        // with tiny chunks: units straddle chunk boundaries
        // constantly and must not corrupt (mirrors the UTF-8 test).
        let text = "ab😀cd\n".repeat(2000);
        let bytes = utf32_bytes(&text, false);
        assert!(bytes.len() > SAMPLE_SIZE);
        let options = LoadOptions {
            chunk_size: 16,
            ..Default::default()
        };
        let b = Buffer::load_with_options(Cursor::new(&bytes), &options).unwrap();
        assert_eq!(b.text(), text);
        assert!(!b.load_metadata().had_invalid_bytes());
        assert_eq!(b.to_bytes(), bytes);
    }

    #[test]
    fn detect_encoding_cases() {
        assert_eq!(detect_encoding(&[]), Encoding::Utf8);
        assert_eq!(detect_encoding(&[0xEF]), Encoding::Utf8);
        assert_eq!(detect_encoding(b"plain ascii text\n"), Encoding::Utf8);
        assert_eq!(detect_encoding(&[0xFF, 0xFE]), Encoding::Utf16Le);
        assert_eq!(detect_encoding(&[0xFE, 0xFF, 0, b'a']), Encoding::Utf16Be);
        assert_eq!(detect_encoding(&[0xEF, 0xBB, 0xBF, b'a']), Encoding::Utf8);
        assert_eq!(
            detect_encoding(&utf16_bytes(
                "hello world, this is long enough",
                false,
                false
            )),
            Encoding::Utf16Le
        );
        assert_eq!(
            detect_encoding(&utf16_bytes(
                "hello world, this is long enough",
                true,
                false
            )),
            Encoding::Utf16Be
        );
    }

    #[test]
    fn tiny_utf16_without_bom_detected_on_perfect_evidence() {
        // Corpus (#113): a 4-byte BOM-less UTF-16LE "ab" was previously
        // read as UTF-8 "a\0b\0" because the heuristic demanded >= 4
        // pairs. Two perfect pairs are now enough to detect, flagged
        // low-confidence because the same bytes could be UTF-8 with NULs.
        for big_endian in [false, true] {
            let bytes = utf16_bytes("ab", big_endian, false);
            assert_eq!(bytes.len(), 4);
            let b = load_bytes(&bytes);
            assert_eq!(b.text(), "ab", "big_endian={big_endian}");
            assert_eq!(
                b.encoding(),
                if big_endian {
                    Encoding::Utf16Be
                } else {
                    Encoding::Utf16Le
                }
            );
            assert!(b.load_metadata().encoding_low_confidence);
            assert_eq!(b.to_bytes(), bytes);
        }
    }

    #[test]
    fn single_pair_sample_stays_utf8() {
        // Corpus (#113): one pair (`a\0`) is indistinguishable from UTF-8
        // `a` followed by a NUL; no heuristic match fires.
        assert_eq!(detect_encoding(&[b'a', 0]), Encoding::Utf8);
        let b = load_bytes(&[b'a', 0]);
        assert_eq!(b.text(), "a\0");
        assert!(!b.load_metadata().encoding_low_confidence);
    }

    #[test]
    fn utf8_with_nuls_is_ambiguous_and_flagged_low_confidence() {
        // Corpus (#113): these bytes are simultaneously UTF-8 with NULs
        // and perfect UTF-16LE ASCII — no detector can tell them apart.
        // The decided behaviour is to take the UTF-16 reading but flag
        // it low-confidence so the shell can warn / retry as UTF-8.
        let bytes = b"a\0b\0c\0d\0e\0f\0g\0h\0";
        let b = load_bytes(bytes);
        assert_eq!(b.encoding(), Encoding::Utf16Le);
        assert_eq!(b.text(), "abcdefgh");
        assert!(b.load_metadata().encoding_low_confidence);
    }

    #[test]
    fn utf16_heuristic_confidence_tiers() {
        // Perfect pattern over >= 16 pairs: trusted silently.
        let long_ascii = utf16_bytes("hello world, this is long enough", false, false);
        let b = load_bytes(&long_ascii);
        assert_eq!(b.encoding(), Encoding::Utf16Le);
        assert!(!b.load_metadata().encoding_low_confidence);

        // BOM detections are authoritative, never low-confidence — even
        // for a 2-char file.
        let bommed = utf16_bytes("ab", false, true);
        let b = load_bytes(&bommed);
        assert_eq!(b.encoding(), Encoding::Utf16Le);
        assert!(!b.load_metadata().encoding_low_confidence);

        // Strong but imperfect (some high bytes non-NUL): detected, but
        // flagged. "aébc" in UTF-16LE: é = U+00E9 -> bytes E9 00 (still a
        // LE hit); use U+0100 pairs to break perfection instead.
        let mut mixed = utf16_bytes("abcdef", false, false);
        // Turn two high bytes non-NUL (units become U+0162/U+0165-ish);
        // 4 of 6 pairs still have NUL high bytes, above the opposite side.
        mixed[3] = 0x01;
        mixed[9] = 0x01;
        let b = load_bytes(&mixed);
        assert_eq!(b.encoding(), Encoding::Utf16Le);
        assert!(b.load_metadata().encoding_low_confidence);
    }

    #[test]
    fn utf16_non_ascii_heavy_without_bom_falls_back_to_utf8() {
        // Corpus (#113): CJK code units have no NUL bytes, so the
        // ASCII-biased heuristic cannot see this as UTF-16. It falls back
        // to UTF-8 (lossily) rather than guessing — BOM-less non-ASCII
        // UTF-16 needs a BOM, documented trade-off.
        let bytes = utf16_bytes("中文中文", false, false);
        assert_eq!(detect_encoding(&bytes), Encoding::Utf8);
        let b = load_bytes(&bytes);
        assert_eq!(b.encoding(), Encoding::Utf8);
        assert!(!b.load_metadata().encoding_low_confidence);
    }

    #[test]
    fn utf8_nuls_past_the_sample_do_not_trigger_utf16() {
        // Corpus (#113): NULs appearing only after the 2 KiB detection
        // sample must not flip a UTF-8 file to UTF-16.
        let mut text = "a".repeat(SAMPLE_SIZE + 64);
        text.push('\0');
        text.push_str("tail");
        let b = load_bytes(text.as_bytes());
        assert_eq!(b.encoding(), Encoding::Utf8);
        assert_eq!(b.text(), text);
        assert!(!b.load_metadata().encoding_low_confidence);
    }

    #[test]
    fn line_ending_detection_cases() {
        assert_eq!(detect_line_endings(""), LineEnding::None);
        assert_eq!(detect_line_endings("no breaks"), LineEnding::None);
        assert_eq!(detect_line_endings("a\nb\n"), LineEnding::Lf);
        assert_eq!(detect_line_endings("a\r\nb\r\n"), LineEnding::Crlf);
        assert_eq!(detect_line_endings("a\rb\r"), LineEnding::Cr);
        assert_eq!(detect_line_endings("a\r\nb\nc\r"), LineEnding::Mixed);
        assert_eq!(detect_line_endings("a\n\n"), LineEnding::Lf);
        assert_eq!(
            count_line_endings("a\r\nb\nc\rd"),
            LineEndingCounts {
                lf: 1,
                crlf: 1,
                cr: 1
            }
        );
        assert_eq!(LineEnding::Crlf.newline_str(), "\r\n");
        assert_eq!(LineEnding::Mixed.newline_str(), "\n");
    }

    #[test]
    fn mixed_line_endings_preserved_on_save() {
        let bytes = b"a\r\nb\nc\rd\r\n".to_vec();
        let b = load_bytes(&bytes);
        assert_eq!(b.text(), "a\r\nb\nc\rd\r\n");
        assert_eq!(b.line_ending(), LineEnding::Mixed);
        assert_eq!(b.to_bytes(), bytes);
        let mut written = Vec::new();
        b.write_to(&mut written).unwrap();
        assert_eq!(written, bytes);
    }

    #[test]
    fn crlf_split_across_chunk_boundary_detected() {
        // > SAMPLE_SIZE bytes so CRLF pairs fall in streamed chunks; place
        // a CR at the very end of a 64 KiB-default chunk is impractical in
        // a unit test, so use small chunks past the sample.
        let mut data = vec![b'a'; SAMPLE_SIZE + 15];
        data.push(b'\r');
        data.push(b'\n');
        data.extend_from_slice(&[b'b'; 64]);
        let options = LoadOptions {
            chunk_size: 16,
            ..Default::default()
        };
        let b = Buffer::load_with_options(Cursor::new(&data), &options).unwrap();
        assert_eq!(b.load_metadata().line_ending_counts.crlf, 1);
        assert_eq!(b.line_ending(), LineEnding::Crlf);
        assert!(b.text().contains("\r\n"));
    }

    #[test]
    fn multibyte_split_across_streamed_chunks_intact() {
        let mut data = vec![b'a'; SAMPLE_SIZE + 15];
        data.extend_from_slice("é".as_bytes()); // straddles a 16-byte chunk
        data.extend_from_slice(&[b'b'; 64]);
        let options = LoadOptions {
            chunk_size: 16,
            ..Default::default()
        };
        let b = Buffer::load_with_options(Cursor::new(&data), &options).unwrap();
        assert!(b.text().contains('é'));
        assert!(!b.load_metadata().had_invalid_bytes());
    }

    #[test]
    fn progress_callback_paints_first_viewport_early() {
        let mut data = String::new();
        for i in 0..400 {
            data.push_str(&format!("line {i}\n"));
        }
        let total = data.len() as u64;
        let options = LoadOptions {
            chunk_size: 64,
            ..Default::default()
        };
        let mut calls: Vec<(u64, usize, String)> = Vec::new();
        let b = Buffer::load_with_progress(Cursor::new(data.as_bytes()), &options, |p, buf| {
            calls.push((p.bytes_read, buf.line_count(), buf.line(0)));
        })
        .unwrap();
        assert!(calls.len() > 1, "expected multiple callbacks");
        // First callback fires before EOF with a paintable first line.
        assert!(calls[0].0 < total, "first callback must precede EOF");
        assert!(calls[0].1 >= 1);
        assert_eq!(calls[0].2, "line 0\n");
        // Progress is monotonic and ends at the full input.
        assert!(calls.windows(2).all(|w| w[0].0 <= w[1].0));
        assert_eq!(calls.last().unwrap().0, total);
        assert_eq!(b.text(), data);
    }

    #[test]
    fn tiny_reads_and_bom_split_across_reads() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("héllo\n".as_bytes());
        let reader = SlowReader {
            data: &bytes,
            pos: 0,
            step: 1,
        };
        let options = LoadOptions {
            chunk_size: 4,
            ..Default::default()
        };
        let b = Buffer::load_with_options(reader, &options).unwrap();
        assert_eq!(b.text(), "héllo\n");
        assert!(b.load_metadata().had_bom);
    }

    #[test]
    fn reader_error_is_returned_not_panicked() {
        let data = vec![b'a'; 8192];
        let reader = FailingReader {
            data: &data,
            pos: 0,
            before_fail: 4096,
        };
        let err = Buffer::load(reader).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
    }

    #[test]
    fn empty_file_loads_as_empty_utf8() {
        let mut calls = 0;
        let b = Buffer::load_with_progress(Cursor::new(vec![]), &LoadOptions::default(), |_, _| {
            calls += 1
        })
        .unwrap();
        assert!(b.is_empty());
        assert_eq!(b.encoding(), Encoding::Utf8);
        assert_eq!(b.line_ending(), LineEnding::None);
        assert_eq!(b.load_metadata().source_bytes, 0);
        assert!(!b.is_large_file());
        assert_eq!(calls, 1);
        assert!(b.to_bytes().is_empty());
    }

    #[test]
    fn bom_only_file_is_empty_with_bom_flag() {
        let b = load_bytes(&[0xEF, 0xBB, 0xBF]);
        assert!(b.is_empty());
        assert!(b.load_metadata().had_bom);
        assert_eq!(b.to_bytes(), vec![0xEF, 0xBB, 0xBF]);
    }

    #[test]
    fn large_file_mode_policy_and_classification() {
        let mode = LargeFileMode::new(1024);
        assert!(!mode.is_large(1023));
        assert!(mode.is_large(1024));
        assert_eq!(
            mode.policy(1023),
            FeaturePolicy {
                soft_wrap: true,
                highlight_scope: HighlightScope::Full,
                lsp_enabled_by_default: true,
            }
        );
        assert_eq!(
            mode.policy(1024),
            FeaturePolicy {
                soft_wrap: false,
                highlight_scope: HighlightScope::ViewportOnly,
                lsp_enabled_by_default: false,
            }
        );

        let options = LoadOptions {
            chunk_size: 64,
            large_file_mode: LargeFileMode::new(100),
        };
        let small = Buffer::load_with_options(Cursor::new(b"short\n"), &options).unwrap();
        assert!(!small.is_large_file());
        assert!(small.feature_policy().lsp_enabled_by_default);

        let big_data = vec![b'x'; 100];
        let big = Buffer::load_with_options(Cursor::new(&big_data), &options).unwrap();
        assert!(big.is_large_file());
        assert_eq!(big.large_file_mode().threshold_bytes, 100);
        let policy = big.feature_policy();
        assert!(!policy.soft_wrap);
        assert_eq!(policy.highlight_scope, HighlightScope::ViewportOnly);
        assert!(!policy.lsp_enabled_by_default);
    }

    #[test]
    fn zero_chunk_size_falls_back_to_default() {
        let options = LoadOptions {
            chunk_size: 0,
            ..Default::default()
        };
        let b = Buffer::load_with_options(Cursor::new(b"hello\n"), &options).unwrap();
        assert_eq!(b.text(), "hello\n");
    }

    #[test]
    fn from_text_records_metadata() {
        let b = Buffer::from_text("a\r\nb\r\n");
        assert_eq!(b.encoding(), Encoding::Utf8);
        assert_eq!(b.line_ending(), LineEnding::Crlf);
        assert_eq!(b.load_metadata().source_bytes, 6);
        assert!(!b.load_metadata().had_bom);
    }

    #[test]
    fn version_stays_zero_during_and_after_load() {
        let mut versions = Vec::new();
        let b = Buffer::load_with_progress(
            Cursor::new(b"a\nb\nc\n".to_vec()),
            &LoadOptions::default(),
            |_, buf| versions.push(buf.version()),
        )
        .unwrap();
        assert!(versions.iter().all(|&v| v == 0));
        assert_eq!(b.version(), 0);
    }

    #[cfg(target_os = "linux")]
    fn peak_rss_bytes() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                let kb: u64 = rest
                    .trim()
                    .trim_end_matches(" kB")
                    .trim()
                    .parse()
                    .unwrap_or(0);
                return kb * 1024;
            }
        }
        0
    }

    // Non-Linux stub: the ignored memory test below still compiles (but is
    // not run by default), and `0` disables the RSS-growth assertion.
    #[cfg(not(target_os = "linux"))]
    fn peak_rss_bytes() -> u64 {
        0
    }

    /// Peak-memory guard for the 100 MB promise: generates a 100 MB file,
    /// streams it into a buffer, and asserts the process peak RSS grew by
    /// less than 3x the file size (plus harness slack). Ignored by default
    /// because it allocates ~100 MB+; run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "generates a 100 MB file; run explicitly with --ignored"]
    fn load_100mb_peak_memory_bounded() {
        use std::io::Write as _;
        let size = 100 * 1024 * 1024u64;
        let path = std::env::temp_dir().join("kestrel-load-test-100mb.txt");
        let chunk = b"    let value = compute(input, 42); // kestrel\n";
        {
            let mut file = std::fs::File::create(&path).unwrap();
            let mut written = 0u64;
            while written < size {
                let n = ((size - written) as usize).min(chunk.len());
                file.write_all(&chunk[..n]).unwrap();
                written += n as u64;
            }
        }
        let file = std::fs::File::open(&path).unwrap();
        let base = peak_rss_bytes();
        let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
        let b = Buffer::load(&mut reader).unwrap();
        let peak = peak_rss_bytes();
        let _ = std::fs::remove_file(&path);
        assert_eq!(b.load_metadata().source_bytes, size);
        assert!(b.is_large_file());
        assert!(!b.load_metadata().had_invalid_bytes());
        assert!(b.line_count() > 1_000_000);
        if base > 0 && peak > base {
            let growth = peak - base;
            assert!(
                growth < 3 * size + 32 * 1024 * 1024,
                "peak growth {growth} bytes exceeded 3x file size + slack"
            );
        }
        let _ = mem::size_of::<Buffer>();
    }

    mod proptest_cases {
        use super::*;
        use tear_pbt::prelude::*;

        /// Loading arbitrary bytes never panics, and the recorded
        /// metadata always agrees with the decoded text.
        #[test]
        fn load_arbitrary_bytes_invariants() {
            property(gens::bytes_len(0..256), |_cx, data: Vec<u8>| {
                let b = Buffer::load(Cursor::new(&data)).unwrap();
                prop_assert_eq!(b.load_metadata().source_bytes, data.len() as u64);
                prop_assert_eq!(b.line_ending(), detect_line_endings(&b.text()));
                prop_assert_eq!(
                    b.load_metadata().had_invalid_bytes(),
                    b.load_metadata().replacement_count > 0
                );
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Valid UTF-8 (no NULs, so the UTF-16 heuristic cannot fire)
        /// round-trips byte-for-byte through load + save.
        #[test]
        fn utf8_roundtrips() {
            const CHARS: &[char] = &[
                'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p',
                'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', 'A', 'B', 'C', 'D', 'E', 'F',
                'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R', 'S', 'T', 'U', 'V',
                'W', 'X', 'Y', 'Z', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', ' ', '\r',
                '\n',
            ];
            property(
                gens::string_of(gens::constant_from(CHARS.iter().copied()), 0..=128),
                |_cx, s: String| {
                    let b = Buffer::load(Cursor::new(s.as_bytes())).unwrap();
                    prop_assert_eq!(b.text(), s.as_str());
                    prop_assert_eq!(b.to_bytes(), s.as_bytes().to_vec());
                    prop_assert!(!b.load_metadata().had_invalid_bytes());
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
