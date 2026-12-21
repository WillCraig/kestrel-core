//! Built-in themes: Kestrel Night, Kestrel Night High Contrast, Kestrel Day.
//!
//! The canonical definitions are the JSON files in `assets/themes/` at the
//! repository root; they are embedded with `include_str!` so the binary
//! ships them and the constructors below can never drift from the files.
//!
//! # Kestrel Night scope colors
//!
//! Dracula-inspired vivid palette on `#282a36` (Dracula is MIT-licensed; no
//! theme files were copied — these values were chosen for Kestrel). The
//! classic Dracula hues cover seven categories; `blue` `#6cb6ff` and `teal`
//! `#57e6d9` are vivid extensions in the same spirit so that parameters and
//! properties are also distinct:
//!
//! | Category   | Scope(s)                              | Color     |
//! |------------|---------------------------------------|-----------|
//! | keyword    | `keyword`                             | `#ff79c6` |
//! | type       | `type`, `entity.name.type`, …        | `#8be9fd` |
//! | function   | `function`, `entity.name.function`, …| `#50fa7b` |
//! | string     | `string`                              | `#f1fa8c` |
//! | number     | `constant.numeric`                    | `#bd93f9` |
//! | constant   | `constant`                            | `#ffb86c` |
//! | macro      | `macro`, `entity.name.constant.macro`| `#ff5555` |
//! | parameter  | `variable.parameter`, `parameter`     | `#6cb6ff` |
//! | property   | `property`, `variable.property`       | `#57e6d9` |
//!
//! Plain Kestrel Night is intentionally *not* WCAG-AA throughout (the dim
//! comment color is part of the look); **Kestrel Night High Contrast** is
//! the AA variant — every text color in it meets 4.5:1 on both the editor
//! background and the current-line background (asserted by tests).

use crate::model::Theme;

/// Named palette slots of Kestrel Night: `(name, "#rrggbb")` pairs.
///
/// Kept from the original stub (classic Dracula slots first), extended with
/// the `blue` and `teal` slots used for parameters and properties.
pub const KESTREL_NIGHT: &[(&str, &str)] = &[
    ("background", "#282a36"),
    ("current_line", "#44475a"),
    ("foreground", "#f8f8f2"),
    ("comment", "#6272a4"),
    ("cyan", "#8be9fd"),
    ("green", "#50fa7b"),
    ("orange", "#ffb86c"),
    ("pink", "#ff79c6"),
    ("purple", "#bd93f9"),
    ("red", "#ff5555"),
    ("yellow", "#f1fa8c"),
    ("blue", "#6cb6ff"),
    ("teal", "#57e6d9"),
];

/// Kestrel Night JSON, embedded from `assets/themes/kestrel-night.json`.
pub const KESTREL_NIGHT_JSON: &str = include_str!("../../../assets/themes/kestrel-night.json");

/// Kestrel Night High Contrast JSON, from `assets/themes/kestrel-night-high-contrast.json`.
pub const KESTREL_NIGHT_HIGH_CONTRAST_JSON: &str =
    include_str!("../../../assets/themes/kestrel-night-high-contrast.json");

/// Kestrel Day (light) JSON, from `assets/themes/kestrel-day.json`.
pub const KESTREL_DAY_JSON: &str = include_str!("../../../assets/themes/kestrel-day.json");

/// Display names of the built-in themes, in battery order.
pub const BUILTIN_NAMES: [&str; 3] = [
    "Kestrel Night",
    "Kestrel Night High Contrast",
    "Kestrel Day",
];

/// Looks up a built-in theme by display name or file stem
/// (`"Kestrel Night"`, `"kestrel-night"`, `"KESTREL NIGHT"`, … all match).
/// Returns `None` for unknown names.
pub fn builtin_theme(name: &str) -> Option<Theme> {
    let key: String = name
        .trim()
        .chars()
        .map(|c| {
            if c == '_' {
                '-'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    match key.as_str() {
        "kestrel night" | "kestrel-night" => Some(Theme::kestrel_night()),
        "kestrel night high contrast" | "kestrel-night-high-contrast" => {
            Some(Theme::kestrel_night_high_contrast())
        }
        "kestrel day" | "kestrel-day" => Some(Theme::kestrel_day()),
        _ => None,
    }
}

/// All built-in themes, in [`BUILTIN_NAMES`] order.
pub fn builtin_themes() -> [Theme; 3] {
    [
        Theme::kestrel_night(),
        Theme::kestrel_night_high_contrast(),
        Theme::kestrel_day(),
    ]
}

impl Theme {
    /// The default dark theme: vivid Dracula-inspired colors on `#282a36`.
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_theme::{Theme, parse_hex};
    /// let night = Theme::kestrel_night();
    /// assert_eq!(night.name, "Kestrel Night");
    /// assert_eq!(night.foreground_for("keyword"), parse_hex("#ff79c6").unwrap());
    /// ```
    pub fn kestrel_night() -> Self {
        Self::from_json_str(KESTREL_NIGHT_JSON).expect("embedded Kestrel Night theme is valid")
    }

    /// The WCAG-AA dark variant: every text color meets 4.5:1 on both the
    /// editor background and the current-line background.
    pub fn kestrel_night_high_contrast() -> Self {
        Self::from_json_str(KESTREL_NIGHT_HIGH_CONTRAST_JSON)
            .expect("embedded Kestrel Night High Contrast theme is valid")
    }

    /// The light variant: saturated dark-on-light counterparts of the
    /// Kestrel Night hues on `#f8f8f5` (also AA throughout).
    pub fn kestrel_day() -> Self {
        Self::from_json_str(KESTREL_DAY_JSON).expect("embedded Kestrel Day theme is valid")
    }
}

/// The nine scope categories the default themes must keep visually distinct,
/// as `(category, representative scope)` pairs.
pub const DISTINCT_SCOPE_CATEGORIES: [(&str, &str); 9] = [
    ("keyword", "keyword.control"),
    ("type", "entity.name.type"),
    ("function", "entity.name.function"),
    ("string", "string.quoted.double"),
    ("number", "constant.numeric"),
    ("constant", "constant.language"),
    ("macro", "entity.name.constant.macro"),
    ("parameter", "variable.parameter"),
    ("property", "property.access"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{parse_hex, Rgba, MIN_CONTRAST_AA};
    use std::collections::HashSet;

    #[test]
    fn palette_const_parses_and_keeps_original_slots() {
        for (name, hex) in KESTREL_NIGHT {
            assert!(parse_hex(hex).is_some(), "{name}");
        }
        // The original stub's slots must not move (other code may key on them).
        assert_eq!(KESTREL_NIGHT[0], ("background", "#282a36"));
        assert_eq!(KESTREL_NIGHT[2], ("foreground", "#f8f8f2"));
        assert_eq!(KESTREL_NIGHT[7], ("pink", "#ff79c6"));
        let names: HashSet<&str> = KESTREL_NIGHT.iter().map(|(n, _)| *n).collect();
        assert_eq!(names.len(), KESTREL_NIGHT.len(), "palette names are unique");
    }

    #[test]
    fn embedded_json_matches_constructors_and_assets() {
        // Constructors parse the embedded asset files; pin that relationship
        // plus the metadata the shell/settings rely on.
        let night = Theme::kestrel_night();
        assert_eq!(night.name, "Kestrel Night");
        assert_eq!(night.appearance, crate::Appearance::Dark);
        assert!(!night.high_contrast);

        let hc = Theme::kestrel_night_high_contrast();
        assert_eq!(hc.name, "Kestrel Night High Contrast");
        assert!(hc.high_contrast);

        let day = Theme::kestrel_day();
        assert_eq!(day.name, "Kestrel Day");
        assert_eq!(day.appearance, crate::Appearance::Light);
        assert!(!day.high_contrast);

        // The settings crate defaults to this exact string.
        assert!(BUILTIN_NAMES.contains(&"Kestrel Night"));
    }

    #[test]
    fn builtin_lookup_accepts_names_and_stems() {
        for theme in builtin_themes() {
            assert_eq!(builtin_theme(&theme.name).unwrap().name, theme.name);
        }
        assert_eq!(
            builtin_theme("kestrel-night").unwrap().name,
            "Kestrel Night"
        );
        assert_eq!(builtin_theme("  KESTREL_DAY ").unwrap().name, "Kestrel Day");
        assert_eq!(
            builtin_theme("kestrel_night_high_contrast").unwrap().name,
            "Kestrel Night High Contrast"
        );
        assert_eq!(builtin_theme("Solarized"), None);
        assert_eq!(builtin_theme(""), None);
    }

    #[test]
    fn builtins_validate_and_have_real_rules() {
        for theme in builtin_themes() {
            theme
                .validate()
                .unwrap_or_else(|e| panic!("{}: {e}", theme.name));
            assert!(theme.rules.len() >= 20, "{} rules", theme.name);
            assert_eq!(theme.format_version, 1);
        }
    }

    #[test]
    fn nine_categories_are_pairwise_distinct_in_every_builtin() {
        for theme in builtin_themes() {
            let colors: Vec<Rgba> = DISTINCT_SCOPE_CATEGORIES
                .iter()
                .map(|(cat, scope)| {
                    let c = theme.foreground_for(scope);
                    assert_ne!(
                        c, theme.ui.foreground,
                        "{}: {cat} fell back to plain fg",
                        theme.name
                    );
                    c
                })
                .collect();
            let unique: HashSet<Rgba> = colors.iter().copied().collect();
            assert_eq!(
                unique.len(),
                DISTINCT_SCOPE_CATEGORIES.len(),
                "{}: category colors must be pairwise distinct: {colors:?}",
                theme.name
            );
        }
    }

    #[test]
    fn kestrel_night_uses_the_dracula_hues_for_core_categories() {
        let night = Theme::kestrel_night();
        let expect = [
            ("keyword.control", "#ff79c6"),
            ("entity.name.type", "#8be9fd"),
            ("entity.name.function", "#50fa7b"),
            ("string.quoted.double", "#f1fa8c"),
            ("constant.numeric", "#bd93f9"),
            ("constant.language", "#ffb86c"),
            ("entity.name.constant.macro", "#ff5555"),
            ("variable.parameter", "#6cb6ff"),
            ("property.access", "#57e6d9"),
            ("comment", "#6272a4"),
        ];
        for (scope, hex) in expect {
            assert_eq!(
                night.foreground_for(scope),
                parse_hex(hex).unwrap(),
                "{scope}"
            );
        }
        assert_eq!(night.ui.background, parse_hex("#282a36").unwrap());
        assert_eq!(night.ui.foreground, parse_hex("#f8f8f2").unwrap());
    }

    #[test]
    fn scope_attributes_showcase_bold_italic_underline() {
        let night = Theme::kestrel_night();
        assert!(night.style_for("comment").italic);
        assert!(night.style_for("variable.parameter").italic);
        assert!(night.style_for("storage.type").bold);
        assert!(night.style_for("markup.heading").bold);
        assert!(night.style_for("markup.link").underline);
        assert!(night.style_for("invalid").bold);
        // And plain code does not accidentally acquire attributes.
        let keyword = night.style_for("keyword.control");
        assert!(!keyword.bold && !keyword.italic && !keyword.underline);
    }

    #[test]
    fn nested_scopes_inherit_from_their_parent_category() {
        let night = Theme::kestrel_night();
        for scope in [
            "string.quoted.single",
            "string.template",
            "function.call",
            "keyword.operator.logical",
            "constant.numeric.hex",
            "entity.name.function.method",
            "type.primitive",
        ] {
            let parent = scope.split('.').next().unwrap();
            // constant.numeric.* must come from constant.numeric, not constant:
            // compare against the immediate category scope instead.
            let category = if scope.starts_with("constant.numeric") {
                "constant.numeric"
            } else if scope.starts_with("entity.name.function") {
                "entity.name.function"
            } else {
                parent
            };
            assert_eq!(
                night.foreground_for(scope),
                night.foreground_for(category),
                "{scope} vs {category}"
            );
        }
    }

    #[test]
    fn high_contrast_meets_wcag_aa_everywhere() {
        let hc = Theme::kestrel_night_high_contrast();
        let violations = hc.contrast_violations(MIN_CONTRAST_AA);
        assert!(
            violations.is_empty(),
            "high contrast must meet AA, got: {violations:?}"
        );
        assert!(hc.meets_wcag_aa());
    }

    #[test]
    fn kestrel_day_meets_wcag_aa_everywhere() {
        let day = Theme::kestrel_day();
        let violations = day.contrast_violations(MIN_CONTRAST_AA);
        assert!(
            violations.is_empty(),
            "day should be AA too: {violations:?}"
        );
        assert!(day.meets_wcag_aa());
    }

    #[test]
    fn plain_night_foreground_is_aa_even_though_comments_are_dim() {
        let night = Theme::kestrel_night();
        // Editor text proper passes AA...
        assert!(night.ui.foreground.contrast_ratio(night.ui.background) >= MIN_CONTRAST_AA);
        // ...but the deliberately dim comment/line-number grays do not,
        // which is exactly why the high-contrast variant exists.
        assert!(!night.meets_wcag_aa());
        let violations = night.contrast_violations(MIN_CONTRAST_AA);
        assert!(
            violations.iter().any(|v| v.scope == "comment"),
            "{violations:?}"
        );
        assert!(
            !violations.iter().any(|v| v.scope == "ui.foreground"),
            "{violations:?}"
        );
    }

    #[test]
    fn palette_const_is_exactly_the_documented_slots() {
        assert_eq!(
            KESTREL_NIGHT,
            &[
                ("background", "#282a36"),
                ("current_line", "#44475a"),
                ("foreground", "#f8f8f2"),
                ("comment", "#6272a4"),
                ("cyan", "#8be9fd"),
                ("green", "#50fa7b"),
                ("orange", "#ffb86c"),
                ("pink", "#ff79c6"),
                ("purple", "#bd93f9"),
                ("red", "#ff5555"),
                ("yellow", "#f1fa8c"),
                ("blue", "#6cb6ff"),
                ("teal", "#57e6d9"),
            ][..]
        );
    }

    #[test]
    fn distinct_scope_categories_are_exactly_the_documented_pairs() {
        // The nine-category tests iterate this constant, so pin the
        // constant itself: a wrong representative scope would otherwise
        // be invisible to them.
        assert_eq!(
            DISTINCT_SCOPE_CATEGORIES,
            [
                ("keyword", "keyword.control"),
                ("type", "entity.name.type"),
                ("function", "entity.name.function"),
                ("string", "string.quoted.double"),
                ("number", "constant.numeric"),
                ("constant", "constant.language"),
                ("macro", "entity.name.constant.macro"),
                ("parameter", "variable.parameter"),
                ("property", "property.access"),
            ]
        );
        let mut scopes: Vec<&str> = DISTINCT_SCOPE_CATEGORIES
            .iter()
            .map(|(_, scope)| *scope)
            .collect();
        let total = scopes.len();
        scopes.sort_unstable();
        scopes.dedup();
        assert_eq!(scopes.len(), total, "representative scopes are distinct");
    }
}
