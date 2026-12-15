//! Easymotion label overlay replay tests (issue #473): candidate
//! labelling on typed sneak gestures, label resolution in Normal /
//! Visual / operator-pending, cancellation, and the public
//! `begin_easymotion` entry point the `<Plug>` routing will call.

use kestrel_vim::easymotion::{EasymotionBegin, EasymotionKind};
use kestrel_vim::state::VimState;
use kestrel_vim::Mode;

fn st(text: &str) -> VimState {
    VimState::new(text)
}

/// Sneak on + easymotion overlay on.
fn em(text: &str) -> VimState {
    let mut s = st(text);
    s.set_sneak(true);
    s.set_easymotion_overlay(true);
    s
}

#[test]
fn overlay_off_by_default_lands_on_first_match() {
    let mut s = st("hello world hello world hello");
    s.set_sneak(true);
    assert!(!s.easymotion_overlay_enabled());
    s.feed("slo");
    assert_eq!(s.cursor(), 3);
    assert!(!s.easymotion_pending());
    assert!(s.easymotion_labels().is_empty());
}

#[test]
fn typed_sneak_labels_every_match_and_label_lands() {
    let mut s = em("hello world hello world hello");
    s.feed("slo");
    // Session pending, nothing has moved yet.
    assert!(s.easymotion_pending());
    assert_eq!(s.cursor(), 0);
    let labels = s.easymotion_labels();
    assert_eq!(
        labels
            .iter()
            .map(|c| (c.label.as_str(), c.offset))
            .collect::<Vec<_>>(),
        vec![("a", 3), ("s", 15), ("d", 27)]
    );
    s.feed("s");
    assert_eq!(s.cursor(), 15);
    assert!(!s.easymotion_pending());

    // First label lands on the first match, like plain sneak.
    let mut s = em("hello world hello world hello");
    s.feed("sloa");
    assert_eq!(s.cursor(), 3);
}

#[test]
fn esc_cancels_the_session_and_resumes_normal_keys() {
    let mut s = em("hello world hello");
    s.feed("slo<Esc>");
    assert!(!s.easymotion_pending());
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.text(), "hello world hello");
    // The Esc consumed only the session: `l` is a motion again.
    s.feed("l");
    assert_eq!(s.cursor(), 1);
}

#[test]
fn unknown_label_cancels_without_moving() {
    let mut s = em("hello world hello");
    s.feed("sloz");
    assert!(!s.easymotion_pending());
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.text(), "hello world hello");
}

#[test]
fn single_match_jumps_immediately_without_a_session() {
    let mut s = em("hello world");
    s.feed("slo");
    assert_eq!(s.cursor(), 3);
    assert!(!s.easymotion_pending());
}

#[test]
fn no_match_never_pends() {
    let mut s = em("hello world");
    s.feed("szz");
    assert_eq!(s.cursor(), 0);
    assert!(!s.easymotion_pending());
}

#[test]
fn backward_sneak_and_counts_keep_first_match_semantics() {
    // Backward jumps are not labelled (forward-only scope, #473).
    let mut s = em("hello world hello");
    s.set_cursor(16);
    s.feed("Slo");
    assert_eq!(s.cursor(), 15);
    assert!(!s.easymotion_pending());

    // A typed count is superseded by the labels: `2slo` offers the
    // label choice instead of landing on the second match.
    let mut s = em("hello world hello world hello");
    s.feed("2slo");
    assert!(s.easymotion_pending());
    assert_eq!(s.cursor(), 0);
    s.feed("a");
    assert_eq!(s.cursor(), 3);
}

#[test]
fn operator_deletes_to_the_labelled_match() {
    // Candidates `aa` at 6 (label a) and 12 (label s).
    let mut s = em("aa bb aa bb aa cc");
    s.feed("dsaa");
    assert!(s.easymotion_pending());
    assert_eq!(s.text(), "aa bb aa bb aa cc");
    s.feed("a");
    // Forward operator-inclusive: through both target chars.
    assert_eq!(s.text(), " bb aa cc");
    assert_eq!(s.cursor(), 0);

    let mut s = em("aa bb aa bb aa cc");
    s.feed("dsaas");
    assert_eq!(s.text(), " cc");
}

#[test]
fn operator_label_jump_dot_repeats() {
    let mut s = em("aa bb aa\nfoo aa bar");
    s.feed("dsaaa");
    assert_eq!(s.text(), "\nfoo aa bar");
    // Dot replays d + sneak target + label through the overlay.
    s.feed("j.");
    assert_eq!(s.text(), "\n bar");
}

#[test]
fn visual_label_extends_and_esc_stays_visual() {
    let mut s = em("hello world hello");
    s.feed("vslo");
    assert!(s.easymotion_pending());
    s.feed("s");
    assert_eq!(s.cursor(), 15);
    assert_eq!(s.visual_selections(), vec![0..16]);

    let mut s = em("hello world hello");
    s.feed("vslo<Esc>");
    assert!(!s.easymotion_pending());
    assert_eq!(s.mode(), Mode::Visual);
    assert_eq!(s.cursor(), 0);
}

#[test]
fn label_jump_records_sneak_repeat() {
    let mut s = em("hello world hello world hello");
    s.feed("slos");
    assert_eq!(s.cursor(), 15);
    // `;` repeats the recorded two-char jump — repeats are never
    // labelled, they land first-match like sneak repeats.
    s.feed(";");
    assert_eq!(s.cursor(), 27);
    assert!(!s.easymotion_pending());
}

#[test]
fn turning_the_overlay_off_drops_a_pending_session() {
    let mut s = em("hello world hello");
    s.feed("slo");
    assert!(s.easymotion_pending());
    s.set_easymotion_overlay(false);
    assert!(!s.easymotion_pending());
    assert_eq!(s.cursor(), 0);
}

#[test]
fn begin_easymotion_one_char_labels_and_lands() {
    let mut s = st("axaxax");
    assert_eq!(
        s.begin_easymotion(EasymotionKind::OneChar, "a"),
        EasymotionBegin::Pending
    );
    assert_eq!(
        s.easymotion_labels()
            .iter()
            .map(|c| (c.label.as_str(), c.offset))
            .collect::<Vec<_>>(),
        vec![("a", 2), ("s", 4)]
    );
    s.feed("s");
    assert_eq!(s.cursor(), 4);
}

#[test]
fn begin_easymotion_captures_a_pending_operator() {
    let mut s = st("axbxax");
    s.feed("d");
    assert_eq!(
        s.begin_easymotion(EasymotionKind::OneChar, "x"),
        EasymotionBegin::Pending
    );
    s.feed("s");
    // df-style inclusive delete through the labelled `x` at 3
    // (candidates are 1/a, 3/s, 5/d).
    assert_eq!(s.text(), "ax");
    assert_eq!(s.cursor(), 0);
}

#[test]
fn begin_easymotion_single_match_jumps_and_miss_changes_nothing() {
    let mut s = st("abca");
    assert_eq!(
        s.begin_easymotion(EasymotionKind::OneChar, "b"),
        EasymotionBegin::Jumped
    );
    assert_eq!(s.cursor(), 1);
    assert!(!s.easymotion_pending());

    let mut s = st("abcabc");
    assert_eq!(
        s.begin_easymotion(EasymotionKind::TwoChar, "zz"),
        EasymotionBegin::NoMatch
    );
    assert_eq!(s.cursor(), 0);
    assert!(!s.easymotion_pending());
}

#[test]
fn begin_easymotion_invalid_target_preserves_pending_operator() {
    let mut s = st("hello world");
    s.feed("d");
    assert_eq!(
        s.begin_easymotion(EasymotionKind::TwoChar, "x"),
        EasymotionBegin::NoMatch
    );
    assert!(s.pending_operator().is_some());
    // The operator still applies to the next motion.
    s.feed("w");
    assert_eq!(s.text(), "world");
}

#[test]
fn two_char_labels_narrow_stepwise() {
    // 58 overlapping `aa` matches: labels are two chars, and the
    // first typed char narrows the offered set to its group.
    let text = "a".repeat(60);
    let mut s = st(&text);
    assert_eq!(
        s.begin_easymotion(EasymotionKind::TwoChar, "aa"),
        EasymotionBegin::Pending
    );
    assert_eq!(s.easymotion_labels().len(), 58);
    s.feed("a");
    assert!(s.easymotion_pending());
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.easymotion_labels().len(), 27);
    assert_eq!(s.easymotion_labels()[0].label, "aa");
    // Second char resolves: `as` is the second candidate (offset 2).
    s.feed("s");
    assert_eq!(s.cursor(), 2);
    assert!(!s.easymotion_pending());
}

/// IdeaVim README-shaped config (#460): `set easymotion` plus the
/// two plug mappings (leader is a space).
fn plug_config(text: &str, option: bool) -> VimState {
    let mut s = st(text);
    let mut cfg = String::new();
    if option {
        cfg.push_str("set easymotion\n");
    }
    cfg.push_str(
        "let mapleader = \" \"\n\
         map <leader>f <Plug>(easymotion-s)\n\
         map <leader>e <Plug>(easymotion-f)\n",
    );
    let diagnostics = s.load_ideavimrc(&cfg);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    s
}

#[test]
fn plug_s_labels_when_set_easymotion() {
    let mut s = plug_config("hello world hello world hello", true);
    s.feed(" flo");
    assert!(s.easymotion_pending());
    assert_eq!(s.cursor(), 0);
    assert_eq!(
        s.easymotion_labels()
            .iter()
            .map(|c| (c.label.as_str(), c.offset))
            .collect::<Vec<_>>(),
        vec![("a", 3), ("s", 15), ("d", 27)]
    );
    s.feed("s");
    assert_eq!(s.cursor(), 15);
}

#[test]
fn plug_s_first_match_without_the_option() {
    // #460 default preserved: with no `set easymotion` and no API
    // overlay, the plug jump lands on the first match.
    let mut s = plug_config("hello world hello world hello", false);
    s.feed(" flo");
    assert!(!s.easymotion_pending());
    assert_eq!(s.cursor(), 3);
}

#[test]
fn plug_f_labels_and_operator_applies() {
    let mut s = plug_config("axbxcxdx", true);
    s.feed(" ex");
    assert!(s.easymotion_pending());
    assert_eq!(
        s.easymotion_labels()
            .iter()
            .map(|c| (c.label.as_str(), c.offset))
            .collect::<Vec<_>>(),
        vec![("a", 1), ("s", 3), ("d", 5), ("f", 7)]
    );
    s.feed("d");
    assert_eq!(s.cursor(), 5);

    // Operator-pending plug jump deletes to the labelled match.
    let mut s = plug_config("hello world hello world hello", true);
    s.feed("d flo");
    assert!(s.easymotion_pending());
    assert_eq!(s.text(), "hello world hello world hello");
    s.feed("s");
    assert_eq!(s.text(), " world hello");
}

#[test]
fn plug_labels_in_visual_via_api_overlay_only() {
    // The API overlay activates plug labels even without the option.
    let mut s = plug_config("hello world hello", false);
    s.set_easymotion_overlay(true);
    s.feed("v flo");
    assert!(s.easymotion_pending());
    s.feed("a");
    assert_eq!(s.cursor(), 3);
    assert_eq!(s.visual_selections(), vec![0..4]);
}
