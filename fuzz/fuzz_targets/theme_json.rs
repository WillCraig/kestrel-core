//! Fuzz the theme JSON loader, validator, serializer, scope resolver, and
//! contrast auditor with arbitrary bytes. Theme files are user-installable
//! input, so every entry point must be total (Ok/Err, never panic/abort).
//!
//! Run: `cargo fuzz run theme_json` (nightly, from the repo root).

#![no_main]

use kestrel_theme::Theme;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(theme) = Theme::from_json_bytes(data) {
        // Exercise every public Theme operation on the accepted parse.
        let _ = theme.validate();
        let _ = theme.style_for("keyword.control");
        let _ = theme.style_for("constant.numeric");
        let _ = theme.foreground_for("entity.name.function");
        let _ = theme.contrast_violations(4.5);
        let _ = theme.meets_wcag_aa();
        if let Ok(json) = theme.to_json_string() {
            let _ = Theme::from_json_str(&json);
        }
    }
    // The &str entry point shares the code path; feed it lossy text too.
    let text = String::from_utf8_lossy(data);
    let _ = Theme::from_json_str(&text);
});
