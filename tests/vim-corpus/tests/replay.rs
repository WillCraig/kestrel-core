//! Replay harness for the Vim conformance corpus.
//!
//! Live today:
//! - schema/coverage checks over every case (`corpus_well_formed`),
//! - final-mode assertions through `kestrel_vim::transition` for cases
//!   flagged `live_mode` (`live_mode_transitions_match_scaffold`),
//! - motion replay for `needs: null` cases against
//!   `kestrel-editor::movement` (`live_motions_replay`),
//! - engine motion replay for `needs: "22"` cases against
//!   `kestrel-vim::motion` (`vim_engine_motions_replay`, including the
//!   `{n}|` column cases since #622),
//! - full-engine replay for `needs: "51"` cases against
//!   `kestrel-vim::state::VimState` (`operators_51_live`: buffer,
//!   cursor, mode, selection anchor and register contents),
//! - full-engine replay for the #98 plugin categories
//!   (`mini_ai_live`, `argtextobj_live`, `commentary_live`,
//!   `surround_live`),
//! - full-engine replay for `needs: "52"` visual/search/ex cases
//!   (`visual_search_52_live`: cases with a known engine gap are pinned
//!   with expected failures in `KNOWN_VISUAL_SEARCH_GAPS`), and for
//!   `needs: "21"` config cases (`config_21_live`).
//!
//! No `#[ignore = "needs #N"]` replay groups remain (#849): every
//! corpus case is exercised by a live test.

use std::collections::{BTreeMap, HashSet};

use kestrel_buffer::Buffer;
use kestrel_editor::movement::{
    line_end, line_start, move_down, move_up, next_grapheme, next_word_start, prev_grapheme,
    prev_word_start, WordKind,
};
use kestrel_vim::motion::{apply_motion, parse_motion, GoalColumn, MotionContext, MotionSpec};
use kestrel_vim::register::{RegisterKind, RegisterName};
use kestrel_vim::search::SearchOptions;
use kestrel_vim::state::VimState;
use kestrel_vim::{transition, Mode};
use kestrel_vim_corpus::{
    char_to_lc, load_corpus, mode_of, valid_insert_cursor, valid_on_char_cursor, Case, Corpus,
    CATEGORY_ALLOWED_NEEDS, CATEGORY_MINIMUMS, MIN_TOTAL_CASES,
};

fn cases_by_category(corpus: &Corpus) -> BTreeMap<&str, usize> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for case in &corpus.cases {
        *counts.entry(case.category.as_str()).or_default() += 1;
    }
    counts
}

/// `needs` issues whose corpus cases are still hidden behind an
/// `#[ignore = "needs #N"]` replay test. Empty since #849 wired every
/// needs group through `replay_full` (and deleted the stale #22
/// ignore): keep the two tables so `corpus_well_formed` still guards
/// against a future ignored group hiding cases unlisted in
/// `KNOWN_IGNORED_CASES`.
const IGNORED_NEEDS: &[&str] = &[];

/// The exact set of corpus cases hidden behind an ignored replay test.
/// Empty: every case is now exercised live. See `IGNORED_NEEDS`.
const KNOWN_IGNORED_CASES: &[(&str, &[&str])] = &[];

#[test]
fn corpus_well_formed() {
    let corpus = load_corpus();
    assert_eq!(corpus.version, 1);
    assert!(
        corpus.cases.len() >= MIN_TOTAL_CASES,
        "corpus has {} cases, need >= {MIN_TOTAL_CASES}",
        corpus.cases.len()
    );

    let mut ids = HashSet::new();
    let counts = cases_by_category(&corpus);
    for (category, minimum) in CATEGORY_MINIMUMS {
        let found = counts.get(*category).copied().unwrap_or(0);
        assert!(
            found >= *minimum,
            "category {category} has {found} cases, need >= {minimum}"
        );
    }

    let mut needs_seen: HashSet<Option<String>> = HashSet::new();
    for case in &corpus.cases {
        assert!(
            ids.insert(case.id.as_str()),
            "duplicate case id {}",
            case.id
        );
        needs_seen.insert(case.needs.clone());

        let allowed = CATEGORY_ALLOWED_NEEDS
            .iter()
            .find(|(name, _)| *name == case.category)
            .map(|(_, needs)| *needs)
            .unwrap_or_else(|| panic!("unknown category {}", case.category));
        assert!(
            allowed.contains(&case.needs.as_deref()),
            "case {}: category {} may not carry needs {:?}",
            case.id,
            case.category,
            case.needs
        );
        if let Some(issue) = &case.needs {
            assert!(
                ["21", "22", "51", "52"].contains(&issue.as_str()),
                "case {}: unknown needs issue {issue}",
                case.id
            );
        }
        // Live (`needs: None`) cases may change the buffer outside the
        // motions category; the allowed-needs table in `lib.rs`
        // restricts which categories may be live. Motion cases never
        // edit.
        if case.needs.is_none() && case.category == "motions" {
            assert_eq!(
                case.expect_buffer, case.buffer,
                "case {}: live motion cases must not change the buffer",
                case.id
            );
        }

        assert_eq!(
            case.mode, "normal",
            "case {}: corpus invariant is starting in Normal mode",
            case.id
        );
        assert!(!case.keys.is_empty(), "case {}: no keys", case.id);
        for token in &case.keys {
            let valid =
                token.chars().count() == 1 || (token.starts_with('<') && token.ends_with('>'));
            assert!(valid, "case {}: bad key token {token:?}", case.id);
        }

        assert_eq!(
            char_to_lc(&case.buffer, case.cursor),
            case.cursor_lc,
            "case {}: initial cursor/lc disagree",
            case.id
        );
        assert!(
            valid_on_char_cursor(&case.buffer, case.cursor),
            "case {}: initial cursor {} is not on a character",
            case.id,
            case.cursor
        );
        assert_eq!(
            char_to_lc(&case.expect_buffer, case.expect_cursor),
            case.expect_cursor_lc,
            "case {}: expected cursor/lc disagree",
            case.id
        );
        let expect_ok = if case.expect_mode == "insert" {
            valid_insert_cursor(&case.expect_buffer, case.expect_cursor)
        } else {
            valid_on_char_cursor(&case.expect_buffer, case.expect_cursor)
        };
        assert!(
            expect_ok,
            "case {}: expected cursor {} invalid for mode {}",
            case.id, case.expect_cursor, case.expect_mode
        );
        if let Some(anchor) = case.sel_anchor {
            assert!(
                valid_on_char_cursor(&case.buffer, anchor),
                "case {}: sel_anchor {anchor} out of range",
                case.id
            );
        }
        if let Some(anchor) = case.expect_sel_anchor {
            assert!(
                valid_on_char_cursor(&case.expect_buffer, anchor),
                "case {}: expect_sel_anchor {anchor} out of range",
                case.id
            );
        }
        if let Some(registers) = &case.registers {
            for name in registers.keys() {
                assert_eq!(
                    name.chars().count(),
                    1,
                    "case {}: register name {name:?} must be one character",
                    case.id
                );
            }
        }
        if case.live_mode {
            assert!(
                mode_of(&case.expect_mode).is_some(),
                "case {}: live_mode cases need a scaffold Mode",
                case.id
            );
        }
    }

    for issue in ["21", "22", "51", "52"] {
        assert!(
            needs_seen.contains(&Some(issue.to_string())),
            "corpus must contain needs #{issue} cases for its ignore group"
        );
    }

    // The cases still hidden behind an ignored `#[ignore = "needs #N"]`
    // replay test must match the pinned known set exactly, so the gap
    // cannot silently grow and stale entries (a newly-live needs group)
    // fail loudly.
    for issue in IGNORED_NEEDS {
        assert!(
            KNOWN_IGNORED_CASES.iter().any(|(known, _)| known == issue),
            "IGNORED_NEEDS lists #{issue} but KNOWN_IGNORED_CASES has no group for it"
        );
    }
    let mut known_ignored: HashSet<&str> = HashSet::new();
    for &(issue, ids) in KNOWN_IGNORED_CASES {
        assert!(
            IGNORED_NEEDS.contains(&issue),
            "KNOWN_IGNORED_CASES lists #{issue}, which is not in IGNORED_NEEDS"
        );
        for &id in ids {
            assert!(
                known_ignored.insert(id),
                "KNOWN_IGNORED_CASES lists duplicate case id {id}"
            );
            let case = corpus
                .cases
                .iter()
                .find(|case| case.id == id)
                .unwrap_or_else(|| panic!("KNOWN_IGNORED_CASES lists unknown/stale case id {id}"));
            assert_eq!(
                case.needs.as_deref(),
                Some(issue),
                "KNOWN_IGNORED_CASES lists {id} under #{issue}, but its needs is {:?}; \
                 update the known ignored set",
                case.needs
            );
        }
    }
    let ignored: HashSet<&str> = corpus
        .cases
        .iter()
        .filter(|case| {
            case.needs
                .as_deref()
                .is_some_and(|issue| IGNORED_NEEDS.contains(&issue))
        })
        .map(|case| case.id.as_str())
        .collect();
    let mut added: Vec<&str> = ignored.difference(&known_ignored).copied().collect();
    added.sort_unstable();
    let mut stale: Vec<&str> = known_ignored.difference(&ignored).copied().collect();
    stale.sort_unstable();
    assert!(
        added.is_empty() && stale.is_empty(),
        "ignored corpus case set drifted from KNOWN_IGNORED_CASES:\n\
         new ignored cases (wire live or add to KNOWN_IGNORED_CASES): {added:?}\n\
         stale known entries / newly-live needs group (remove from KNOWN_IGNORED_CASES): {stale:?}"
    );

    // Known #52 engine gaps stay replayed as expected failures; validate
    // each pinned entry names a real #52 case and carries its reason.
    for &(id, reason) in KNOWN_VISUAL_SEARCH_GAPS {
        assert!(
            !reason.is_empty(),
            "KNOWN_VISUAL_SEARCH_GAPS entry {id} must document the failure"
        );
        let case = corpus
            .cases
            .iter()
            .find(|case| case.id == id)
            .unwrap_or_else(|| panic!("KNOWN_VISUAL_SEARCH_GAPS lists unknown/stale case id {id}"));
        assert_eq!(
            case.needs.as_deref(),
            Some("52"),
            "KNOWN_VISUAL_SEARCH_GAPS lists {id}, but its needs is {:?}",
            case.needs
        );
    }
}

fn transition_key(token: &str) -> &str {
    match token {
        "<Esc>" => "escape",
        other => other,
    }
}

#[test]
fn live_mode_transitions_match_scaffold() {
    let corpus = load_corpus();
    let mut checked = 0_usize;
    for case in &corpus.cases {
        if !case.live_mode {
            continue;
        }
        checked += 1;
        let mut mode = mode_of(&case.mode).expect("corpus modes map to scaffold Mode");
        for token in &case.keys {
            mode = transition(mode, transition_key(token));
        }
        assert_eq!(
            Some(mode),
            mode_of(&case.expect_mode),
            "case {}: scaffold final mode mismatch",
            case.id
        );
    }
    assert!(checked > 0, "expected some live_mode cases");
}

/// Vim Normal-mode invariant applied after raw `movement` results:
/// the cursor sits on a character (column 0 on an empty line).
fn vim_clamp(text: &str, pos: usize) -> usize {
    let ls = line_start(text, pos);
    let le = line_end(text, pos);
    if le == ls {
        ls
    } else {
        pos.min(prev_grapheme(text, le))
    }
}

fn first_nonblank(text: &str, pos: usize) -> usize {
    let mut p = line_start(text, pos);
    while matches!(text.chars().nth(p), Some(' ' | '\t')) {
        p += 1;
    }
    p
}

/// Vertical steps for a counted `j`/`k`: Vim clamps the count to the
/// lines that exist (extra steps do not slide to the document end),
/// while a single step on the boundary line itself still applies the
/// movement crate's edge behaviour. `move_down` on the last line would
/// otherwise overshoot when a count exceeds the remaining lines.
fn vertical_steps(text: &str, pos: usize, count: usize, down: bool) -> usize {
    let buffer = Buffer::from_text(text);
    let line = buffer.line_of_char(pos.min(buffer.len_chars()));
    let last = buffer.line_count().saturating_sub(1);
    let room = if down { last - line } else { line };
    if room == 0 {
        1
    } else {
        count.min(room)
    }
}

fn goto_line(text: &str, one_based: usize) -> usize {
    let buffer = Buffer::from_text(text);
    let idx = one_based
        .saturating_sub(1)
        .min(buffer.line_count().saturating_sub(1));
    first_nonblank(text, buffer.line_start_char(idx))
}

/// Minimal live interpreter: only the motions backed by
/// `kestrel-editor::movement` today (h l w b 0 ^ $ j k gj gk gg G with
/// counts). `gj`/`gk` equal `j`/`k` because Will's config sets `nowrap`
/// (and the expr mapping falls back to real lines whenever a count is
/// present). `h`/`l` are clamped to the current line (Vim never crosses
/// a break); every motion ends with the Normal-mode cursor clamp.
fn replay_live_motions(case: &Case) -> usize {
    let text = &case.buffer;
    let mut pos = case.cursor;
    let mut goal: Option<usize> = None;
    let mut count: Option<usize> = None;
    let mut pending_g = false;

    let n_of = |count: Option<usize>| count.unwrap_or(1);

    for token in &case.keys {
        if pending_g {
            pending_g = false;
            let n = n_of(count);
            count = None;
            match token.as_str() {
                "g" => {
                    pos = goto_line(text, n);
                    goal = None;
                }
                "j" => {
                    for _ in 0..vertical_steps(text, pos, n, true) {
                        let (p, g) = move_down(text, pos, goal);
                        pos = p;
                        goal = g;
                    }
                }
                "k" => {
                    for _ in 0..vertical_steps(text, pos, n, false) {
                        let (p, g) = move_up(text, pos, goal);
                        pos = p;
                        goal = g;
                    }
                }
                other => panic!("case {}: unsupported g-token {other:?}", case.id),
            }
            pos = vim_clamp(text, pos);
            continue;
        }

        let mut chars = token.chars();
        let single = if token.chars().count() == 1 {
            chars.next()
        } else {
            None
        };
        if let Some(digit) = single.filter(|c| c.is_ascii_digit()) {
            if digit == '0' && count.is_none() {
                pos = line_start(text, pos);
                goal = None;
                pos = vim_clamp(text, pos);
            } else {
                let d = digit.to_digit(10).expect("ascii digit") as usize;
                count = Some(count.unwrap_or(0) * 10 + d);
            }
            continue;
        }

        match token.as_str() {
            "g" => pending_g = true,
            "h" => {
                for _ in 0..n_of(count) {
                    let ls = line_start(text, pos);
                    pos = prev_grapheme(text, pos).max(ls);
                }
                goal = None;
                count = None;
            }
            "l" => {
                for _ in 0..n_of(count) {
                    let ls = line_start(text, pos);
                    let le = line_end(text, pos);
                    let max_pos = if le == ls {
                        ls
                    } else {
                        prev_grapheme(text, le)
                    };
                    pos = next_grapheme(text, pos).min(max_pos);
                }
                goal = None;
                count = None;
            }
            "w" => {
                for _ in 0..n_of(count) {
                    pos = next_word_start(text, pos, WordKind::Word);
                }
                goal = None;
                count = None;
            }
            "b" => {
                for _ in 0..n_of(count) {
                    pos = prev_word_start(text, pos, WordKind::Word);
                }
                goal = None;
                count = None;
            }
            "$" => {
                for _ in 1..n_of(count) {
                    let (p, _) = move_down(text, pos, None);
                    pos = p;
                }
                pos = line_end(text, pos);
                goal = None;
                count = None;
            }
            "^" => {
                pos = first_nonblank(text, pos);
                goal = None;
                count = None;
            }
            "j" => {
                for _ in 0..vertical_steps(text, pos, n_of(count), true) {
                    let (p, g) = move_down(text, pos, goal);
                    pos = p;
                    goal = g;
                }
                count = None;
            }
            "k" => {
                for _ in 0..vertical_steps(text, pos, n_of(count), false) {
                    let (p, g) = move_up(text, pos, goal);
                    pos = p;
                    goal = g;
                }
                count = None;
            }
            "G" => {
                let buffer = Buffer::from_text(text);
                let line = count.unwrap_or_else(|| buffer.line_count());
                pos = goto_line(text, line);
                goal = None;
                count = None;
            }
            "<Esc>" => {}
            other => panic!(
                "case {}: live harness cannot replay token {other:?}; \
                 move the case behind its needs-issue ignore group",
                case.id
            ),
        }
        pos = vim_clamp(text, pos);
    }

    pos
}

#[test]
fn live_motions_replay() {
    let corpus = load_corpus();
    let mut checked = 0_usize;
    for case in &corpus.cases {
        if case.needs.is_some() || case.category != "motions" {
            continue;
        }
        checked += 1;
        let pos = replay_live_motions(case);
        assert_eq!(
            pos, case.expect_cursor,
            "case {}: live motion replay landed at {pos}, expected {} (keys {:?})",
            case.id, case.expect_cursor, case.keys
        );
        assert_eq!(
            case.expect_mode, "normal",
            "case {}: live motions end Normal",
            case.id
        );
    }
    assert!(checked > 0, "expected some live motion cases");
}

/// Splits a case's key tokens into engine motions, greedily: corpus
/// motion sequences are one or two motions (`fx;`, `3fx`), and a buffer
/// of tokens parses only once the motion body is complete.
fn split_engine_motions(case: &Case) -> Vec<MotionSpec> {
    let mut specs = Vec::new();
    let mut buf = String::new();
    for token in &case.keys {
        buf.push_str(token);
        if let Some(spec) = parse_motion(&buf) {
            specs.push(spec);
            buf.clear();
        }
    }
    assert!(
        buf.is_empty(),
        "case {}: trailing unparseable motion keys {buf:?}",
        case.id
    );
    specs
}

/// Replays a `needs: "22"` motion case against `kestrel-vim::motion`
/// (#22/#87). A failed motion (`None`) leaves the cursor in place,
/// matching the corpus's no-move expectations.
fn replay_engine_motions(case: &Case) -> usize {
    let buffer = Buffer::from_text(&case.buffer);
    let line = buffer.line_of_char(case.cursor.min(buffer.len_chars()));
    let col = case.cursor - buffer.line_start_char(line);
    let mut ctx = MotionContext::new(GoalColumn::Column(col));
    let mut pos = case.cursor;
    for spec in split_engine_motions(case) {
        if let Some(next) = apply_motion(&case.buffer, pos, spec, &mut ctx) {
            pos = next;
        }
    }
    pos
}

#[test]
fn vim_engine_motions_replay() {
    let corpus = load_corpus();
    let mut checked = 0_usize;
    let mut failures: Vec<String> = Vec::new();
    for case in &corpus.cases {
        if case.needs_issue() != Some(22) {
            continue;
        }
        // `{n}|` column cases replay live since the motion landed (#622).
        checked += 1;
        let pos = replay_engine_motions(case);
        if pos != case.expect_cursor
            || case.expect_buffer != case.buffer
            || case.expect_mode != "normal"
        {
            failures.push(format!(
                "{}: landed at {pos}, expected {} (keys {:?})",
                case.id, case.expect_cursor, case.keys
            ));
        }
    }
    assert!(
        checked > 50,
        "expected the #22 motion families to replay live"
    );
    assert!(
        failures.is_empty(),
        "engine motion mismatches ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Normal => "normal",
        Mode::Insert => "insert",
        Mode::Visual => "visual",
        Mode::VisualLine => "visual_line",
        Mode::VisualBlock => "visual_block",
        Mode::Select => "select",
        Mode::SelectLine => "select_line",
        Mode::SelectBlock => "select_block",
        Mode::Replace => "replace",
    }
}

/// Corpus register values use Vim's text form: linewise contents end
/// with `'\n'`. The engine stores linewise rows without a trailing
/// break, so normalize before comparing.
fn corpus_register_text(content: &kestrel_vim::register::RegisterContent) -> String {
    match content.kind {
        RegisterKind::Linewise if !content.text.is_empty() => format!("{}\n", content.text),
        _ => content.text.clone(),
    }
}

/// Checks the registers listed by a case (`None` = untouched). Returns
/// the first mismatch, in the shared corpus replay wording.
fn register_problem(vim: &VimState, case: &Case) -> Option<String> {
    let registers = case.registers.as_ref()?;
    for (name, expect) in registers {
        let reg = name.chars().next().expect("one-char register name");
        let got = RegisterName::from_char(reg).and_then(|n| vim.registers().get(n));
        let got_text = got.as_ref().map(corpus_register_text).unwrap_or_default();
        match expect {
            None => {
                if !got_text.is_empty() {
                    return Some(format!(
                        "register {name:?} = {got_text:?}, expected untouched (keys {:?})",
                        case.keys
                    ));
                }
            }
            Some(want) => {
                if got_text != *want {
                    return Some(format!(
                        "register {name:?} = {got_text:?}, expected {want:?} (keys {:?})",
                        case.keys
                    ));
                }
            }
        }
    }
    None
}

/// Replays one `needs: "51"` case against `VimState` and returns the
/// first mismatch found (empty string when the case passes).
/// Options mirror the corpus assumptions (README): `shiftwidth=4`,
/// no file name (newline entry keeps its legacy copy-indent/plain
/// `<CR>` behaviour; the #595 editor-style opener indent applies
/// only to buffers with a detected language), the pointer-style
/// unnamed register
/// (`clipboard=unnamedplus` is Will's config default in the engine;
/// the corpus asserts pointer-model register contents), and the
/// commentary/surround/mini-ai/argtextobj plugins enabled — since
/// #351 (#462 for argtextobj) those gestures are gated on their
/// `set` options (off by default), and the corpus categories pin
/// Will's configured behaviour.
fn replay_case_51(case: &Case) -> String {
    let mut vim = VimState::with_options(
        &case.buffer,
        SearchOptions {
            ignorecase: false,
            smartcase: false,
            wrapscan: true,
            hlsearch: false,
            incsearch: false,
        },
    );
    let mut options = vim.options().clone();
    options.commentary = true;
    options.surround = true;
    options.mini_ai = true;
    options.argtextobj = true;
    vim.set_options(options);
    vim.registers_mut().set_unnamedplus(false);
    vim.set_shiftwidth(4);
    vim.set_cursor(case.cursor);
    for token in &case.keys {
        vim.feed(token);
    }
    if vim.text() != case.expect_buffer {
        return format!(
            "buffer {:?}, expected {:?} (keys {:?})",
            vim.text(),
            case.expect_buffer,
            case.keys
        );
    }
    if vim.cursor() != case.expect_cursor {
        return format!(
            "cursor {}, expected {} (keys {:?})",
            vim.cursor(),
            case.expect_cursor,
            case.keys
        );
    }
    if mode_name(vim.mode()) != case.expect_mode {
        return format!(
            "mode {}, expected {} (keys {:?})",
            mode_name(vim.mode()),
            case.expect_mode,
            case.keys
        );
    }
    if let Some(problem) = register_problem(&vim, case) {
        return problem;
    }
    String::new()
}

/// Replays one case against the full `kestrel-vim` engine using Will's
/// shipped config (so `ignorecase`+`smartcase`, the LazyVim `n`/`N`
/// mappings, `jj`/`<Space>`/`<leader>ur`, `>gv`/`<gv` and plugin
/// options match the corpus assumptions), with `shiftwidth=4` and the
/// pointer-style unnamed register as in [`replay_case_51`].
///
/// Returns the first mismatch, or an empty string when the case passes.
fn replay_full(case: &Case) -> String {
    let mut vim = VimState::new(&case.buffer);
    let diagnostics = vim.load_shipped_ideavimrc();
    assert!(
        diagnostics.is_empty(),
        "shipped ideavimrc has diagnostics: {diagnostics:?}"
    );
    let mut options = vim.options().clone();
    options.commentary = true;
    options.surround = true;
    options.mini_ai = true;
    options.argtextobj = true;
    vim.set_options(options);
    vim.registers_mut().set_unnamedplus(false);
    vim.set_shiftwidth(4);
    vim.set_cursor(case.cursor);
    for token in &case.keys {
        vim.feed(token);
    }
    if vim.text() != case.expect_buffer {
        return format!(
            "buffer {:?}, expected {:?} (keys {:?})",
            vim.text(),
            case.expect_buffer,
            case.keys
        );
    }
    if vim.cursor() != case.expect_cursor {
        return format!(
            "cursor {}, expected {} (keys {:?})",
            vim.cursor(),
            case.expect_cursor,
            case.keys
        );
    }
    if mode_name(vim.mode()) != case.expect_mode {
        return format!(
            "mode {}, expected {} (keys {:?})",
            mode_name(vim.mode()),
            case.expect_mode,
            case.keys
        );
    }
    if let Some(problem) = register_problem(&vim, case) {
        return problem;
    }
    if let Some(problem) = selection_anchor_problem(&vim, case) {
        return problem;
    }
    String::new()
}

/// Compares `expect_sel_anchor` against the final visual selection.
///
/// `VimState` exposes `visual_selections()` (ranges + head cursor) but
/// no raw anchor field, so the fixed end is reconstructed from those:
/// charwise/block anchors are exact endpoints; for linewise selections
/// the public range does not encode the anchor's column, so only the
/// anchor line is asserted (all four #52 linewise cases start at column 0
/// except `vis-vip-001`, which is a pinned engine gap for its cursor).
fn selection_anchor_problem(vim: &VimState, case: &Case) -> Option<String> {
    let sels = vim.visual_selections();
    let mode = vim.mode();
    let in_visual = matches!(
        mode,
        Mode::Visual
            | Mode::VisualLine
            | Mode::VisualBlock
            | Mode::Select
            | Mode::SelectLine
            | Mode::SelectBlock
    );
    let expect = case.expect_sel_anchor;
    match expect {
        None => {
            if in_visual || !sels.is_empty() {
                return Some(format!(
                    "expected no visual selection, ended in mode {} with selections {sels:?} (keys {:?})",
                    mode_name(mode),
                    case.keys
                ));
            }
            None
        }
        Some(expected) => {
            if !in_visual || sels.is_empty() {
                return Some(format!(
                    "expected selection anchor {expected}, ended in mode {} with selections {sels:?} (keys {:?})",
                    mode_name(mode),
                    case.keys
                ));
            }
            let buffer = Buffer::from_text(vim.text());
            let cursor = vim.cursor();
            let len = buffer.len_chars();
            match mode {
                Mode::Visual | Mode::Select => {
                    if sels.len() != 1 {
                        return Some(format!(
                            "expected one charwise selection, got {sels:?} (keys {:?})",
                            case.keys
                        ));
                    }
                    let range = &sels[0];
                    let actual = if range.is_empty() {
                        range.start
                    } else {
                        let lo = range.start;
                        let hi = range.end - 1;
                        if cursor == lo && cursor == hi {
                            cursor
                        } else if cursor == lo {
                            hi
                        } else if cursor == hi {
                            lo
                        } else {
                            return Some(format!(
                                "cursor {cursor} is not an endpoint of charwise selection {range:?} (keys {:?})",
                                case.keys
                            ));
                        }
                    };
                    if actual != expected {
                        return Some(format!(
                            "selection anchor {actual}, expected {expected} (cursor {cursor}, selections {sels:?}, keys {:?})",
                            case.keys
                        ));
                    }
                    None
                }
                Mode::VisualLine | Mode::SelectLine => {
                    if sels.len() != 1 {
                        return Some(format!(
                            "expected one linewise selection, got {sels:?} (keys {:?})",
                            case.keys
                        ));
                    }
                    let range = &sels[0];
                    let first_line = buffer.line_of_char(range.start.min(len));
                    let last_line = if range.is_empty() {
                        first_line
                    } else {
                        buffer.line_of_char((range.end - 1).min(len.saturating_sub(1)))
                    };
                    let cursor_line = buffer.line_of_char(cursor.min(len));
                    let anchor_line = if first_line == last_line {
                        first_line
                    } else if cursor_line == first_line {
                        last_line
                    } else if cursor_line == last_line {
                        first_line
                    } else {
                        return Some(format!(
                            "cursor line {cursor_line} is not an endpoint of linewise selection lines {first_line}..={last_line} (keys {:?})",
                            case.keys
                        ));
                    };
                    let expected_line = buffer.line_of_char(expected.min(len));
                    if expected_line != anchor_line {
                        return Some(format!(
                            "linewise selection anchor line {anchor_line}, expected line {expected_line} (expected offset {expected}, selections {sels:?}, keys {:?})",
                            case.keys
                        ));
                    }
                    None
                }
                Mode::VisualBlock | Mode::SelectBlock => {
                    let mut left: Option<usize> = None;
                    let mut right = 0_usize;
                    for range in &sels {
                        if range.end > range.start {
                            let line = buffer.line_of_char(range.start.min(len));
                            let ls = buffer.line_start_char(line);
                            let l = range.start - ls;
                            let r = (range.end - 1).min(len.saturating_sub(1)) - ls;
                            left = Some(left.map_or(l, |cur: usize| cur.min(l)));
                            right = right.max(r);
                        }
                    }
                    let Some(left) = left else {
                        if expected == cursor {
                            return None;
                        }
                        return Some(format!(
                            "empty block selection anchored at cursor {cursor}, expected {expected} (keys {:?})",
                            case.keys
                        ));
                    };
                    let cursor_line = buffer.line_of_char(cursor.min(len));
                    let cursor_ls = buffer.line_start_char(cursor_line);
                    let cursor_col = cursor.saturating_sub(cursor_ls);
                    if cursor_col != left && cursor_col != right {
                        return Some(format!(
                            "cursor column {cursor_col} is not an endpoint of block columns {left}..={right} (keys {:?})",
                            case.keys
                        ));
                    }
                    let first_line = buffer.line_of_char(sels[0].start.min(len));
                    let last_line = buffer.line_of_char(sels[sels.len() - 1].start.min(len));
                    let anchor_line = if first_line == last_line {
                        first_line
                    } else if cursor_line == first_line {
                        last_line
                    } else if cursor_line == last_line {
                        first_line
                    } else {
                        return Some(format!(
                            "cursor line {cursor_line} is not an endpoint of block selection lines {first_line}..={last_line} (keys {:?})",
                            case.keys
                        ));
                    };
                    let anchor_col = if left == right {
                        left
                    } else if cursor_col == left {
                        right
                    } else {
                        left
                    };
                    let actual = buffer.line_start_char(anchor_line) + anchor_col;
                    if actual != expected {
                        return Some(format!(
                            "block selection anchor {actual}, expected {expected} (cursor {cursor}, selections {sels:?}, keys {:?})",
                            case.keys
                        ));
                    }
                    None
                }
                _ => None,
            }
        }
    }
}

/// Known `needs: "52"` cases where the merged engine still diverges
/// from Vim (#849). Each entry is replayed and asserted to fail, so an
/// unlisted regression fails the test and a fixed case fails as stale
/// until it is removed from this list. The reason names the expected
/// vs actual behaviour and the likely engine file.
const KNOWN_VISUAL_SEARCH_GAPS: &[(&str, &str)] = &[
    (
        "ex-suball-001",
        "engine leaves cursor 0 after :%s; expected 6 (first nonblank of the last changed line 1). Likely crates/vim/src/ex.rs execute_substitute (first_sub_line is overwritten while applying lines bottom-up).",
    ),
    (
        "search-dn-001",
        "engine deletes backward to the previous match (buffer \"start Foo middle FOO end foo\", cursor 17); expected forward delete to the next match (buffer \"start Foo middle foo foo\", cursor 21) (`?foo<CR>dn` with LazyVim onoremap n -> N after ?). Likely crates/vim/src/state.rs feed_mapped: when the buffered `d` prefix flushes on `n`, the arriving `n` is dispatched unmapped with the backward search direction instead of the operator-pending mapping.",
    ),
    (
        "search-gn2-001",
        "engine replaces the visual selection (anchor 17, cursor 19); expected visual gn to extend from the existing anchor (anchor 6, cursor 19). Likely crates/vim/src/state.rs do_gn/gn_target.",
    ),
    (
        "search-vis-n-001",
        "engine ends at cursor 29 with selection 29..31 (derived anchor 30); expected visual ? then LazyVim n to leave anchor 29/cursor 29. Likely crates/vim/src/state.rs dispatch_visual: the `?` arm is missing (only `/` begins a search), so the keys after `?` run as visual motions.",
    ),
    (
        "search-vis-q-001",
        "engine ends at cursor 29 with selection 29..31 (derived anchor 30); expected visual ? to move cursor to 21 keeping anchor 29. Likely crates/vim/src/state.rs dispatch_visual: missing `?` arm (only `/` begins a search).",
    ),
    (
        "vis-vip-001",
        "engine selects the paragraph linewise but leaves cursor 26 (anchor 0); expected visual_line cursor 16 (column 0 of the last paragraph line) with anchor 2 (initial cursor). Likely crates/vim/src/state.rs select_text_object linewise branch (head parked at end of last line instead of line start; anchor replaced with range.start).",
    ),
];

/// Corpus cases the merged `kestrel-vim` engine does not satisfy yet. Each
/// is a real divergence from Vim (see the case's `notes`/README), pinned
/// here so the replay stays a regression gate: the test fails if an
/// unlisted case regresses *or* a listed case starts passing (delete it
/// from this list then).
const KNOWN_ENGINE_GAPS: &[&str] = &[];

/// Live replay of every `needs: "51"` case (operators, text objects,
/// registers, insert entries, dot-repeat) against `VimState` (#51).
#[test]
fn operators_51_live() {
    let corpus = load_corpus();
    let mut checked = 0_usize;
    let mut failures: Vec<String> = Vec::new();
    for case in &corpus.cases {
        if case.needs_issue() != Some(51) {
            continue;
        }
        checked += 1;
        let problem = replay_case_51(case);
        if !problem.is_empty() {
            failures.push(format!("{}: {problem}", case.id));
        }
    }
    assert!(
        checked > 200,
        "expected the #51 families to replay live, checked {checked}"
    );
    let unexpected: Vec<&String> = failures
        .iter()
        .filter(|f| {
            !KNOWN_ENGINE_GAPS
                .iter()
                .any(|id| f.starts_with(&format!("{id}:")))
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "#51 replay mismatches ({}):\n{}",
        unexpected.len(),
        unexpected
            .iter()
            .map(|f| f.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let fixed: Vec<&&str> = KNOWN_ENGINE_GAPS
        .iter()
        .filter(|id| !failures.iter().any(|f| f.starts_with(&format!("{id}:"))))
        .collect();
    assert!(
        fixed.is_empty(),
        "these cases now pass; remove them from KNOWN_ENGINE_GAPS: {fixed:?}"
    );
}

/// Live replay of every `needs: None` case in one #98 plugin category
/// against `VimState` (mini.ai `iq`/`aq`/`ib`/`ab` text objects land
/// in the mini-ai PR of #98; each sibling plugin adds its own test
/// below as it flips).
fn replay_plugin_category(category: &str) -> usize {
    let corpus = load_corpus();
    let mut checked = 0_usize;
    let mut failures: Vec<String> = Vec::new();
    for case in &corpus.cases {
        if case.category != category {
            continue;
        }
        assert!(
            case.needs.is_none(),
            "case {}: category {category} should be fully live after its #98 PR",
            case.id
        );
        checked += 1;
        let problem = replay_case_51(case);
        if !problem.is_empty() {
            failures.push(format!("{}: {problem}", case.id));
        }
    }
    assert!(
        failures.is_empty(),
        "{category} replay mismatches ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
    checked
}

#[test]
fn surround_live() {
    let checked = replay_plugin_category("surround");
    assert!(
        checked >= 20,
        "expected the surround cases to replay live, checked {checked}"
    );
}

#[test]
fn commentary_live() {
    let checked = replay_plugin_category("commentary");
    assert!(
        checked >= 10,
        "expected the commentary cases to replay live, checked {checked}"
    );
}

#[test]
fn argtextobj_live() {
    let checked = replay_plugin_category("argtextobj");
    assert!(
        checked >= 10,
        "expected the argtextobj cases to replay live, checked {checked}"
    );
}

#[test]
fn mini_ai_live() {
    let checked = replay_plugin_category("mini-ai");
    assert!(
        checked >= 10,
        "expected the mini-ai cases to replay live, checked {checked}"
    );
}

/// Live replay of every `needs: "52"` case (visual modes, search and ex)
/// against `VimState` with Will's shipped config (#52/#849).
///
/// The six cases in [`KNOWN_VISUAL_SEARCH_GAPS`] are still exercised and
/// asserted to fail with their current mismatch; everything else must
/// pass. A listed case that starts passing (remove it from the list) or
/// an unlisted failure both fail this test.
#[test]
fn visual_search_52_live() {
    let corpus = load_corpus();
    let mut checked = 0_usize;
    let mut failures: Vec<(String, String)> = Vec::new();
    for case in &corpus.cases {
        if case.needs_issue() != Some(52) {
            continue;
        }
        checked += 1;
        let problem = replay_full(case);
        if !problem.is_empty() {
            failures.push((case.id.clone(), problem));
        }
    }
    assert!(
        checked >= 54,
        "expected all #52 visual/search/ex cases to replay live, checked {checked}"
    );
    let unexpected: Vec<String> = failures
        .iter()
        .filter(|(id, _)| {
            !KNOWN_VISUAL_SEARCH_GAPS
                .iter()
                .any(|(known, _)| *known == id)
        })
        .map(|(id, problem)| format!("{id}: {problem}"))
        .collect();
    assert!(
        unexpected.is_empty(),
        "#52 replay mismatches ({}):\n{}",
        unexpected.len(),
        unexpected.join("\n")
    );
    let fixed: Vec<&str> = KNOWN_VISUAL_SEARCH_GAPS
        .iter()
        .filter(|(id, _)| !failures.iter().any(|(failed, _)| failed == id))
        .map(|(id, _)| *id)
        .collect();
    assert!(
        fixed.is_empty(),
        "these #52 cases now pass; remove them from KNOWN_VISUAL_SEARCH_GAPS: {fixed:?}"
    );
}

/// Live replay of every `needs: "21"` config case (jj escape, <Space>
/// Nop, <leader>ur, <Esc>) against `VimState` with Will's shipped config.
#[test]
fn config_21_live() {
    let corpus = load_corpus();
    let mut checked = 0_usize;
    let mut failures: Vec<String> = Vec::new();
    for case in &corpus.cases {
        if case.needs_issue() != Some(21) {
            continue;
        }
        checked += 1;
        let problem = replay_full(case);
        if !problem.is_empty() {
            failures.push(format!("{}: {problem}", case.id));
        }
    }
    assert!(
        checked >= 6,
        "expected the #21 config cases to replay live, checked {checked}"
    );
    assert!(
        failures.is_empty(),
        "#21 replay mismatches ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
