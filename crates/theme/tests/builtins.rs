//! Behaviour tests over the shipped theme files in `assets/themes/`:
//! the exact JSON a user would install must load, resolve scopes, and
//! meet the contrast promises in the issue acceptance criteria.

use kestrel_theme::{builtin_theme, builtin_themes, Theme, MIN_CONTRAST_AA};
use std::path::PathBuf;

fn asset(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/themes")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

#[test]
fn asset_files_load_and_match_the_embedded_constructors() {
    let night = Theme::from_json_str(&asset("kestrel-night.json")).unwrap();
    assert_eq!(night, Theme::kestrel_night());

    let hc = Theme::from_json_str(&asset("kestrel-night-high-contrast.json")).unwrap();
    assert_eq!(hc, Theme::kestrel_night_high_contrast());

    let day = Theme::from_json_str(&asset("kestrel-day.json")).unwrap();
    assert_eq!(day, Theme::kestrel_day());
}

#[test]
fn builtin_lookup_by_name_returns_each_shipped_theme() {
    let names: Vec<String> = builtin_themes().iter().map(|t| t.name.clone()).collect();
    assert_eq!(
        names,
        [
            "Kestrel Night",
            "Kestrel Night High Contrast",
            "Kestrel Day"
        ]
    );
    for name in &names {
        assert_eq!(builtin_theme(name).unwrap().name, *name);
    }
}

#[test]
fn high_contrast_asset_meets_wcag_aa_4_5_for_all_text() {
    let hc = Theme::from_json_str(&asset("kestrel-night-high-contrast.json")).unwrap();
    assert!(hc.high_contrast);
    let violations = hc.contrast_violations(MIN_CONTRAST_AA);
    assert!(violations.is_empty(), "{violations:?}");
    assert!(hc.meets_wcag_aa());
}

#[test]
fn representative_code_tokens_get_distinct_vivid_styles_at_night() {
    let night = Theme::kestrel_night();
    let cases: [(&str, &str, bool, bool); 5] = [
        // (scope, hex, bold, italic)
        ("keyword.control", "#ff79c6", false, false),
        ("entity.name.function", "#50fa7b", false, false),
        ("string.quoted.double", "#f1fa8c", false, false),
        ("constant.numeric.decimal", "#bd93f9", false, false),
        ("comment.line", "#6272a4", false, true),
    ];
    for (scope, hex, bold, italic) in cases {
        let style = night.style_for(scope);
        assert_eq!(style.foreground.to_hex(), hex, "{scope}");
        assert_eq!(style.bold, bold, "{scope}");
        assert_eq!(style.italic, italic, "{scope}");
    }
}
