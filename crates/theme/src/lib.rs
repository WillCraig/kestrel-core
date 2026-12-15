//! Themes: the theme model (UI colors + syntax scope styles), the JSON
//! loader, and the built-in themes shipped in `assets/themes/`.
//!
//! The default dark theme, **Kestrel Night**, takes after Dracula
//! Colorful's vivid palette (Dracula is MIT-licensed; no theme files are
//! copied). **Kestrel Night High Contrast** meets WCAG AA (4.5:1) for every
//! text color, and **Kestrel Day** is the light variant.
//!
//! # Scope resolution
//!
//! Syntax scopes are dot-separated (`"keyword.control"`,
//! `"entity.name.function"`, `"constant.numeric"`, …). [`Theme::style_for`]
//! resolves a scope to a [`ResolvedStyle`] by per-field cascade: the rule
//! with the most matching dot-segments wins each field (color, bold,
//! italic, underline), ties go to the later rule, and anything unspecified
//! falls back to the editor foreground / `false`. A selector matches when
//! it equals the scope or is a prefix ending at a dot boundary; `"*"`
//! matches everything.
//!
//! # Examples
//!
//! ```
//! use kestrel_theme::{Theme, parse_hex};
//!
//! let night = Theme::kestrel_night();
//! assert_eq!(night.name, "Kestrel Night");
//! assert_eq!(
//!     night.style_for("keyword.control").foreground,
//!     parse_hex("#ff79c6").unwrap(),
//! );
//! assert!(night.style_for("comment").italic);
//!
//! // User themes load from JSON with the same semantics.
//! let custom = Theme::from_json_str(r##"{
//!     "name": "Mine",
//!     "scopes": [{ "scope": "string", "foreground": "#50fa7b" }]
//! }"##).unwrap();
//! assert_eq!(custom.foreground_for("string.quoted"), parse_hex("#50fa7b").unwrap());
//! ```
//!
//! # Contrast
//!
//! [`Theme::contrast_violations`] audits every text color against the
//! backgrounds it can land on; [`Theme::meets_wcag_aa`] is the 4.5:1 check.
//!
//! ```
//! use kestrel_theme::Theme;
//! assert!(Theme::kestrel_night_high_contrast().meets_wcag_aa());
//! assert!(Theme::kestrel_day().meets_wcag_aa());
//! ```

pub mod color;
pub mod defaults;
pub mod model;

pub use color::{
    contrast_ratio, parse_hex, relative_luminance, Rgba, MIN_CONTRAST_AA, MIN_CONTRAST_AAA,
    MIN_NON_TEXT_CONTRAST,
};
pub use defaults::{
    builtin_theme, builtin_themes, BUILTIN_NAMES, DISTINCT_SCOPE_CATEGORIES, KESTREL_DAY_JSON,
    KESTREL_NIGHT, KESTREL_NIGHT_HIGH_CONTRAST_JSON, KESTREL_NIGHT_JSON,
};
pub use model::{
    Appearance, ContrastViolation, ResolvedStyle, ScopeRule, Theme, ThemeError, UiColors,
    MAX_NAME_LEN, MAX_RULES, MAX_SCOPE_LEN, MAX_THEME_BYTES, SUPPORTED_FORMAT_VERSION,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_stub_api_still_works() {
        // Pre-existing public API from the stub crate: Rgba tuple fields,
        // parse_hex semantics, and the KESTREL_NIGHT palette constant.
        assert_eq!(parse_hex("#ff79c6"), Some(Rgba(0xff, 0x79, 0xc6, 255)));
        assert_eq!(parse_hex("#ff79c680"), Some(Rgba(0xff, 0x79, 0xc6, 0x80)));
        assert_eq!(parse_hex("ff79c6"), None);
        for (name, hex) in KESTREL_NIGHT {
            assert!(parse_hex(hex).is_some(), "{name}");
        }
        assert_eq!(KESTREL_NIGHT[0], ("background", "#282a36"));
    }

    #[test]
    fn reexports_match_module_paths() {
        assert_eq!(color::parse_hex("#ff79c6"), parse_hex("#ff79c6"));
        assert_eq!(KESTREL_NIGHT[7], ("pink", "#ff79c6"));
        assert_eq!(model::SUPPORTED_FORMAT_VERSION, SUPPORTED_FORMAT_VERSION);
        assert_eq!(
            model::Theme::kestrel_night().name,
            Theme::kestrel_night().name
        );
    }
}
