//! RGBA colors, hex parsing/formatting, and WCAG 2.x contrast math.
//!
//! Colors cross the JSON boundary as `"#rrggbb"` (opaque) or `"#rrggbbaa"`
//! strings. Contrast uses the WCAG relative-luminance formula over the RGB
//! channels; alpha is ignored (composite translucent colors yourself first).

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Minimum contrast ratio for normal text at WCAG 2.x level AA.
pub const MIN_CONTRAST_AA: f64 = 4.5;
/// Minimum contrast ratio for normal text at WCAG 2.x level AAA.
pub const MIN_CONTRAST_AAA: f64 = 7.0;
/// Minimum contrast ratio for non-text UI components (WCAG 2.x AA, 1.4.11).
pub const MIN_NON_TEXT_CONTRAST: f64 = 3.0;

/// An sRGB color with 8 bits per channel, including alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    /// Creates an opaque color.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self(r, g, b, 255)
    }

    /// Returns the red channel.
    pub const fn r(self) -> u8 {
        self.0
    }

    /// Returns the green channel.
    pub const fn g(self) -> u8 {
        self.1
    }

    /// Returns the blue channel.
    pub const fn b(self) -> u8 {
        self.2
    }

    /// Returns the alpha channel (`255` is fully opaque).
    pub const fn a(self) -> u8 {
        self.3
    }

    /// Returns this color with a different alpha channel.
    pub const fn with_alpha(self, alpha: u8) -> Self {
        Self(self.0, self.1, self.2, alpha)
    }

    /// Parses `"#rrggbb"` or `"#rrggbbaa"` (hex digits are case-insensitive).
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_theme::Rgba;
    /// assert_eq!(Rgba::parse("#ff79c6"), Some(Rgba::rgb(0xff, 0x79, 0xc6)));
    /// assert_eq!(Rgba::parse("ff79c6"), None);
    /// ```
    pub fn parse(s: &str) -> Option<Self> {
        parse_hex(s)
    }

    /// Formats as `"#rrggbb"`, or `"#rrggbbaa"` when the color is translucent.
    pub fn to_hex(self) -> String {
        if self.3 == 255 {
            format!("#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
        } else {
            format!("#{:02x}{:02x}{:02x}{:02x}", self.0, self.1, self.2, self.3)
        }
    }

    /// WCAG relative luminance in `0.0..=1.0` (alpha ignored).
    pub fn luminance(self) -> f64 {
        relative_luminance(self)
    }

    /// WCAG contrast ratio against `other`, in `1.0..=21.0`. Symmetric.
    pub fn contrast_ratio(self, other: Self) -> f64 {
        contrast_ratio(self, other)
    }
}

impl fmt::Display for Rgba {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for Rgba {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Rgba {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        parse_hex(&s).ok_or_else(|| {
            de::Error::custom(format!(
                "invalid color {s:?}: expected \"#rrggbb\" or \"#rrggbbaa\""
            ))
        })
    }
}

/// Parses `"#rrggbb"` or `"#rrggbbaa"`.
///
/// The leading `#` is required and the `#rgb` shorthand is not accepted, so a
/// theme file cannot silently mean two different colors.
pub fn parse_hex(s: &str) -> Option<Rgba> {
    let h = s.strip_prefix('#')?;
    // Reject non-hex bytes up front: u8::from_str_radix accepts a leading
    // '+' sign, which would otherwise let "#+f79c6" parse as a colour.
    if !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(h.get(i..i + 2)?, 16).ok();
    match h.len() {
        6 => Some(Rgba(byte(0)?, byte(2)?, byte(4)?, 255)),
        8 => Some(Rgba(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
        _ => None,
    }
}

/// WCAG 2.x relative luminance of `c` (sRGB linearization, alpha ignored).
pub fn relative_luminance(c: Rgba) -> f64 {
    fn linearize(channel: u8) -> f64 {
        let s = f64::from(channel) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linearize(c.0) + 0.7152 * linearize(c.1) + 0.0722 * linearize(c.2)
}

/// WCAG contrast ratio between `a` and `b`: `(Llighter + 0.05) / (Ldarker + 0.05)`.
///
/// Always in `1.0..=21.0`; identical colors give `1.0`, black vs white `21.0`.
pub fn contrast_ratio(a: Rgba, b: Rgba) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_opaque_and_translucent_hex() {
        assert_eq!(parse_hex("#ff79c6"), Some(Rgba(0xff, 0x79, 0xc6, 255)));
        assert_eq!(parse_hex("#FF79C6"), Some(Rgba(0xff, 0x79, 0xc6, 255)));
        assert_eq!(parse_hex("#ff79c680"), Some(Rgba(0xff, 0x79, 0xc6, 0x80)));
        assert_eq!(Rgba::parse("#00000000"), Some(Rgba(0, 0, 0, 0)));
    }

    #[test]
    fn rejects_malformed_hex() {
        for bad in [
            "ff79c6",     // missing '#'
            "#fff",       // shorthand is not accepted
            "#ff79c",     // too short
            "#ff79c61",   // 7 digits: neither 6 nor 8
            "#ff79c6111", // 9 digits: too long
            "#gggggg",    // non-hex
            "#ff79cg",
            "",
            "#",
            "# ff79c6",
            "##ff79c6",
            "#+f79c6", // from_str_radix accepts a leading '+': must not parse
            "#f+79c6",
            "#ff79c+",
        ] {
            assert_eq!(parse_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn hex_round_trip() {
        assert_eq!(Rgba::rgb(0xff, 0x79, 0xc6).to_hex(), "#ff79c6");
        assert_eq!(Rgba(0xff, 0x79, 0xc6, 0x80).to_hex(), "#ff79c680");
        assert_eq!(Rgba(0, 0, 0, 255).to_hex(), "#000000");
        assert_eq!(Rgba(0xab, 0xcd, 0xef, 0x12).to_string(), "#abcdef12");
    }

    #[test]
    fn with_alpha_replaces_only_alpha() {
        assert_eq!(Rgba::rgb(1, 2, 3).with_alpha(7), Rgba(1, 2, 3, 7));
    }

    #[test]
    fn channel_accessors_and_method_wrappers() {
        let c = Rgba(10, 20, 30, 40);
        assert_eq!(c.r(), 10);
        assert_eq!(c.g(), 20);
        assert_eq!(c.b(), 30);
        assert_eq!(c.a(), 40);
        assert_eq!(Rgba::rgb(1, 2, 3).a(), 255, "rgb() is opaque");
        assert_eq!(c.luminance(), relative_luminance(c));
        let white = Rgba::rgb(255, 255, 255);
        let black = Rgba::rgb(0, 0, 0);
        assert!((black.contrast_ratio(white) - 21.0).abs() < 1e-9);
        assert_eq!(black.contrast_ratio(white), contrast_ratio(black, white));
    }

    #[test]
    fn serde_round_trips_hex_strings_and_rejects_bad_colors() {
        let c = Rgba(0xff, 0x79, 0xc6, 0x80);
        assert_eq!(serde_json::to_string(&c).unwrap(), "\"#ff79c680\"");
        assert_eq!(serde_json::from_str::<Rgba>("\"#ff79c680\"").unwrap(), c);
        assert_eq!(
            serde_json::from_str::<Rgba>("\"#FF79C6\"").unwrap(),
            Rgba::rgb(0xff, 0x79, 0xc6)
        );
        let err = serde_json::from_str::<Rgba>("\"red\"").unwrap_err();
        assert!(err.to_string().contains("invalid color"), "{err}");
        assert!(serde_json::from_str::<Rgba>("42").is_err(), "non-string color");
    }

    #[test]
    fn luminance_uses_linear_segment_for_dark_channels() {
        // Channel 10/255 = 0.0392 <= 0.03928 takes the linear (s/12.92)
        // segment; with equal channels the weights sum to 1.
        let expected = (10.0 / 255.0) / 12.92;
        let actual = relative_luminance(Rgba::rgb(10, 10, 10));
        assert!((actual - expected).abs() < 1e-12, "{actual} vs {expected}");
        assert!((actual - 0.003_035_269_835_488_375).abs() < 1e-12);
    }

    #[test]
    fn rejects_unicode_and_trailing_junk_hex() {
        for bad in ["#ééé", "#ff79c6 ", "#ff79c6\n", "#ﬀ79c6"] {
            assert_eq!(parse_hex(bad), None, "{bad:?}");
        }
        assert_eq!(
            parse_hex("#FF79C6FF"),
            Some(Rgba(0xff, 0x79, 0xc6, 255)),
            "uppercase translucent hex parses"
        );
    }

    #[test]
    fn luminance_endpoints() {
        assert!(relative_luminance(Rgba::rgb(0, 0, 0)).abs() < 1e-12);
        assert!((relative_luminance(Rgba::rgb(255, 255, 255)) - 1.0).abs() < 1e-12);
        // Alpha does not participate.
        assert_eq!(
            relative_luminance(Rgba(10, 20, 30, 0)),
            relative_luminance(Rgba(10, 20, 30, 255))
        );
    }

    #[test]
    fn contrast_endpoints_and_known_values() {
        let black = Rgba::rgb(0, 0, 0);
        let white = Rgba::rgb(255, 255, 255);
        assert!((contrast_ratio(black, white) - 21.0).abs() < 1e-9);
        assert!((contrast_ratio(white, black) - 21.0).abs() < 1e-9);
        assert!((contrast_ratio(white, white) - 1.0).abs() < 1e-12);
        // Dracula foreground on Dracula background is comfortably AAA.
        let fg = parse_hex("#f8f8f2").unwrap();
        let bg = parse_hex("#282a36").unwrap();
        assert!(
            contrast_ratio(fg, bg) > MIN_CONTRAST_AAA,
            "{}",
            contrast_ratio(fg, bg)
        );
        // Dracula comment on background deliberately fails AA (dim by design);
        // the high-contrast theme exists for AA text. See defaults tests.
        let comment = parse_hex("#6272a4").unwrap();
        assert!(contrast_ratio(comment, bg) < MIN_CONTRAST_AA);
    }

    proptest! {
        #[test]
        fn hex_round_trips_for_any_color(r: u8, g: u8, b: u8, a: u8) {
            let c = Rgba(r, g, b, a);
            prop_assert_eq!(parse_hex(&c.to_hex()), Some(c));
        }

        #[test]
        fn contrast_is_symmetric_bounded_and_self_is_one(
            r1: u8, g1: u8, b1: u8, r2: u8, g2: u8, b2: u8,
        ) {
            let (x, y) = (Rgba::rgb(r1, g1, b1), Rgba::rgb(r2, g2, b2));
            let ratio = contrast_ratio(x, y);
            prop_assert!((ratio - contrast_ratio(y, x)).abs() < 1e-9);
            prop_assert!((1.0..=21.0 + 1e-9).contains(&ratio), "ratio={ratio}");
            prop_assert!((contrast_ratio(x, x) - 1.0).abs() < 1e-9);
            prop_assert!((relative_luminance(x) - x.luminance()).abs() < 1e-12);
        }

        #[test]
        fn parse_hex_never_panics(s: String) {
            let _ = parse_hex(&s);
            let _ = Rgba::parse(&s);
        }
    }
}
