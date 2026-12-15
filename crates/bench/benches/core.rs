use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use kestrel_settings::{jsonc, Settings, SettingsStack};

fn buffer_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    c.bench_function("buffer/insert_middle_100k_lines", |b| {
        let mut buf = Buffer::from_text(&text);
        let mid = buf.len_chars() / 2;
        b.iter(|| buf.insert(black_box(mid), "x"));
    });
    c.bench_function("buffer/load_100k_lines", |b| {
        b.iter(|| Buffer::from_text(black_box(&text)))
    });
}

fn search_benches(c: &mut Criterion) {
    let paths: Vec<String> = (0..10_000)
        .map(|i| format!("src/module_{i}/file_{i}.rs"))
        .collect();
    c.bench_function("search/fuzzy_10k_paths", |b| {
        b.iter(|| {
            paths
                .iter()
                .filter_map(|p| fuzzy_score(black_box("modfile9"), p))
                .count()
        })
    });
}

/// A realistic hand-written settings file: comments, trailing commas,
/// every top-level key and several per-language sections.
const SETTINGS_TEXT: &str = r#"{
    // Kestrel user settings
    "tab_width": 2,
    "font_size": 15.5,
    "theme": "Kestrel Night",
    "vim_mode": false,
    "soft_wrap": true,
    "formatter": "prettier",
    "lsp": {
        "enabled": true,
        "command": "typescript-language-server",
        "args": ["--stdio", "--log-level", "off"],
    },
    "languages": {
        "rust": { "tab_width": 4, "formatter": "rustfmt", "lsp": { "command": "rust-analyzer" } },
        "swift": { "tab_width": 4, "formatter": "swift-format", "lsp": { "enabled": true } },
        "python": { "tab_width": 4, "formatter": "ruff format" },
        "c": { "tab_width": 4, "lsp": { "command": "clangd", "args": ["--background-index"] } },
        "cpp": { "tab_width": 4, "lsp": { "command": "clangd" } },
        "typescript": { "tab_width": 2, "formatter": "prettier --write" },
    },
}
"#;

const PROJECT_TEXT: &str = r#"{
    /* per-worktree overrides */
    "tab_width": 4,
    "languages": {
        "rust": { "formatter": "rustfmt --edition 2021" },
        "python": { "lsp": { "command": "pyright" } },
    },
}
"#;

fn settings_benches(c: &mut Criterion) {
    c.bench_function("settings/parse_jsonc", |b| {
        b.iter(|| jsonc::parse(black_box(SETTINGS_TEXT)).unwrap())
    });
    c.bench_function("settings/resolve_layers", |b| {
        let mut stack = SettingsStack::new();
        stack.set_user_text(SETTINGS_TEXT).unwrap();
        stack.set_project_text(PROJECT_TEXT).unwrap();
        b.iter(|| stack.resolve().unwrap())
    });
    c.bench_function("settings/json_schema", |b| b.iter(Settings::json_schema));
}

criterion_group!(benches, buffer_benches, search_benches, settings_benches);
criterion_main!(benches);
