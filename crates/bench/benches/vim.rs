//! Criterion benches for the Vim key-sequence engine
//! (`kestrel-vim::state::VimState`, issues #51/#52).
//!
//! Each iteration builds a fresh state over a small code-like buffer and
//! feeds a key sequence, so the numbers are per-gesture latencies
//! including engine construction. Budgets live in
//! `crates/bench/budgets.toml` (target: well under 50 µs per keystroke,
//! #96).

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_vim::easymotion::EasymotionKind;
use kestrel_vim::search::{SearchDirection, SearchOptions, SearchState};
use kestrel_vim::state::VimState;

const SNIPPET: &str = "fn compute_value(input: &str) -> i32 {\n    let parsed = input.trim().parse().unwrap_or(0);\n    parsed * 2 + 1\n}\n";

fn fresh() -> VimState {
    let mut vim = VimState::new(black_box(SNIPPET));
    vim.set_cursor(black_box(3));
    vim
}

fn vim_benches(c: &mut Criterion) {
    c.bench_function("vim/feed_dw", |b| {
        b.iter(|| {
            let mut vim = fresh();
            black_box(vim.feed("dw"));
            black_box(vim.cursor())
        })
    });

    c.bench_function("vim/feed_ciw_insert", |b| {
        b.iter(|| {
            let mut vim = fresh();
            black_box(vim.feed("ciwcomputed<Esc>"));
            black_box(vim.cursor())
        })
    });

    c.bench_function("vim/feed_dot_repeat", |b| {
        b.iter(|| {
            let mut vim = fresh();
            black_box(vim.feed("dw"));
            black_box(vim.feed("."));
            black_box(vim.cursor())
        })
    });

    // Issue #96 acceptance: one keystroke that edits a buffer, with
    // Will's shipped ideavimrc applied (setup is untimed; the budget
    // is < 50 µs per keystroke, entry `vim/keystroke_to_edit`).
    c.bench_function("vim/keystroke_to_edit", |b| {
        b.iter_batched(
            || {
                let mut vim = fresh();
                vim.load_shipped_ideavimrc();
                vim
            },
            |mut vim| {
                black_box(vim.feed("x"));
                black_box(vim.cursor())
            },
            BatchSize::SmallInput,
        )
    });

    // Leader mapping resolution (`<leader>ff` -> finder) with the
    // shipped ideavimrc applied (issue #96).
    c.bench_function("vim/feed_leader_ff", |b| {
        b.iter_batched(
            || {
                let mut vim = fresh();
                vim.load_shipped_ideavimrc();
                vim
            },
            |mut vim| {
                black_box(vim.feed(" ff"));
                black_box(vim.cursor())
            },
            BatchSize::SmallInput,
        )
    });

    // mini.ai any-quote text object (#98): `diq` inside a string.
    c.bench_function("vim/feed_diq", |b| {
        b.iter(|| {
            let mut vim = VimState::new(black_box("let greeting = \"hello world\";\n"));
            vim.set_cursor(black_box(18));
            black_box(vim.feed("diq"));
            black_box(vim.cursor())
        })
    });

    // mini.ai any-bracket text object (#98): `dib` inside nested calls.
    c.bench_function("vim/feed_dib", |b| {
        b.iter(|| {
            let mut vim = VimState::new(black_box("outer(inner(alpha, beta), gamma)\n"));
            vim.set_cursor(black_box(17));
            black_box(vim.feed("dib"));
            black_box(vim.cursor())
        })
    });

    // argtextobj (#98): `dia` deletes the current argument.
    c.bench_function("vim/feed_dia", |b| {
        b.iter(|| {
            let mut vim = VimState::new(black_box("result = compute(alpha, beta, gamma)\n"));
            vim.set_cursor(black_box(25));
            black_box(vim.feed("dia"));
            black_box(vim.cursor())
        })
    });

    // vim-commentary (#98): `gcc` toggles the current line.
    c.bench_function("vim/feed_gcc", |b| {
        b.iter(|| {
            let mut vim = VimState::new(black_box("int x = 1;\nint y = 2;\nint z = 3;\n"));
            vim.set_cursor(black_box(15));
            black_box(vim.feed("gcc"));
            black_box(vim.cursor())
        })
    });

    // vim-surround (#98): `ysiw"` wraps the current word.
    c.bench_function("vim/feed_ysiw", |b| {
        b.iter(|| {
            let mut vim = VimState::new(black_box("say hello there friend\n"));
            vim.set_cursor(black_box(4));
            black_box(vim.feed("ysiw\""));
            black_box(vim.cursor())
        })
    });

    // vim-surround (#98): `ds"` deletes the surrounding quotes.
    c.bench_function("vim/feed_ds", |b| {
        b.iter(|| {
            let mut vim = VimState::new(black_box("say \"hello\" there\n"));
            vim.set_cursor(black_box(5));
            black_box(vim.feed("ds\""));
            black_box(vim.cursor())
        })
    });

    // Easymotion label computation (#473): begin a two-char label
    // session and read the offered labels over a 100k-line buffer
    // with a match on every line (candidates cap at the
    // two-char label space). Setup (state construction) is untimed.
    c.bench_function("vim/easymotion_labels_100k_lines", |b| {
        b.iter_batched(
            || {
                let text = "let value = compute(alpha, beta);\n".repeat(100_000);
                VimState::new(black_box(&text))
            },
            |mut vim| {
                black_box(vim.begin_easymotion(EasymotionKind::TwoChar, black_box("co")));
                black_box(vim.easymotion_labels())
            },
            BatchSize::SmallInput,
        )
    });

    // Issue #466: repeated incsearch preview polls with the same
    // pattern (the shell polls per frame while typing, and hlsearch
    // polls `all_matches` likewise) reuse the compiled-regex cache
    // instead of `Regex::new` per poll. Setup (untimed) warms the
    // cache via `set_pattern`; one iteration is 16 polls.
    c.bench_function("vim/search_preview_repeated", |b| {
        b.iter_batched(
            || {
                let mut s = SearchState::new(SearchOptions {
                    ignorecase: true,
                    smartcase: true,
                    wrapscan: true,
                    hlsearch: true,
                    incsearch: true,
                });
                s.set_pattern(black_box("parsed"), SearchDirection::Forward)
                    .unwrap();
                s
            },
            |s| {
                for _ in 0..16 {
                    black_box(s.incsearch_match(SNIPPET, 0, "parsed", SearchDirection::Forward));
                }
            },
            BatchSize::SmallInput,
        )
    });

    // One macro play: record `dw`, then replay it with `@a`.
    c.bench_function("vim/feed_macro_play", |b| {
        b.iter(|| {
            let mut vim = fresh();
            black_box(vim.feed("qadwq"));
            black_box(vim.feed("@a"));
            black_box(vim.cursor())
        })
    });
}

criterion_group!(benches, vim_benches);
criterion_main!(benches);
