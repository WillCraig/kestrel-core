//! Regression tests for the generated C header (`include/kestrel.h`, #400).
//!
//! cbindgen copies capi doc comments into C block comments verbatim. A
//! doc comment that literally spells a C block-comment delimiter — the
//! closing sequence in particular — ends the C comment early and leaves
//! the rest of the sentence as stray tokens, which breaks C compilation
//! of the header and clang-module builds in the iPad app (this is what
//! the `"/* %s */"` example in the `kestrel_editor_vim_set_commentstring`
//! docs did). These tests pin the header valid: a delimiter scan that
//! always runs, plus a compile-as-C check when a host compiler exists
//! (CI runners on ubuntu-latest and macos-latest both ship one).

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn header_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("include/kestrel.h")
}

fn read_header() -> String {
    let path = header_path();
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

/// Scan the header the way a C lexer sees comments, collecting hygiene
/// errors: a block-comment opener nested inside a block comment, a
/// closing delimiter outside any comment, or an unterminated block
/// comment / string / char literal at EOF. Delimiters inside string or
/// char literals in code are not comment delimiters and are ignored.
fn comment_delimiter_errors(text: &str) -> Vec<String> {
    #[derive(PartialEq)]
    enum State {
        Code,
        BlockComment,
        LineComment,
        String,
        Char,
    }

    let bytes = text.as_bytes();
    let mut errors = Vec::new();
    let mut state = State::Code;
    let mut line = 1usize;
    let mut block_comments = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied();
        if c == b'\n' {
            line += 1;
            if state == State::LineComment {
                state = State::Code;
            }
            i += 1;
            continue;
        }
        match state {
            State::Code => {
                if c == b'/' && next == Some(b'*') {
                    state = State::BlockComment;
                    block_comments += 1;
                    i += 2;
                } else if c == b'/' && next == Some(b'/') {
                    state = State::LineComment;
                    i += 2;
                } else if c == b'*' && next == Some(b'/') {
                    errors.push(format!("stray closing delimiter at line {line}"));
                    i += 2;
                } else if c == b'"' {
                    state = State::String;
                    i += 1;
                } else if c == b'\'' {
                    state = State::Char;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            State::BlockComment => {
                if c == b'/' && next == Some(b'*') {
                    errors.push(format!(
                        "nested comment opener at line {line} \
                         (a delimiter spelled out in a doc comment?)"
                    ));
                    i += 2;
                } else if c == b'*' && next == Some(b'/') {
                    state = State::Code;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            State::LineComment => {
                i += 1;
            }
            State::String => {
                if c == b'\\' {
                    i += 2;
                } else if c == b'"' {
                    state = State::Code;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            State::Char => {
                if c == b'\\' {
                    i += 2;
                } else if c == b'\'' {
                    state = State::Code;
                    i += 1;
                } else {
                    i += 1;
                }
            }
        }
    }
    if state == State::BlockComment {
        errors.push("unterminated block comment at end of header".to_string());
    } else if state == State::String {
        errors.push("unterminated string literal at end of header".to_string());
    } else if state == State::Char {
        errors.push("unterminated char literal at end of header".to_string());
    }
    if block_comments == 0 {
        errors.push("no block comments found (wrong file?)".to_string());
    }
    errors
}

#[test]
fn header_has_no_nested_or_stray_comment_delimiters() {
    let errors = comment_delimiter_errors(&read_header());
    assert!(
        errors.is_empty(),
        "kestrel.h comment hygiene failed (#400); reword the offending \
         doc comment instead of spelling C comment delimiters in it:\n{}",
        errors.join("\n")
    );
}

/// The delimiter scanner itself must catch the original bug shape — a
/// doc example of a block comment inside a doc comment — so the guard
/// above cannot silently rot into a no-op.
#[test]
fn delimiter_scan_catches_the_original_bug() {
    // Unquoted, so the premature close is followed by plain code/markup
    // tokens and the real closing delimiter lands outside any comment.
    let buggy = "/**\n * Visual `gc`, e.g. /* %s */. An explicit value\n */\nint x;\n";
    let errors = comment_delimiter_errors(buggy);
    assert!(
        errors.iter().any(|e| e.contains("nested comment opener")),
        "expected a nested-opener error, got: {errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("stray closing delimiter")),
        "expected a stray-closer error, got: {errors:?}"
    );
    assert!(
        comment_delimiter_errors("/**\n * Regular docs.\n */\nint x;\n").is_empty(),
        "clean header snippet must scan clean"
    );
}

fn find_c_compiler() -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(cc) = std::env::var("CC") {
        if !cc.trim().is_empty() {
            candidates.push(cc);
        }
    }
    candidates.extend(["cc", "clang", "gcc"].map(str::to_string));
    candidates.into_iter().find(|cand| {
        Command::new(cand)
            .arg("--version")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    })
}

#[test]
fn header_compiles_as_c() {
    let Some(compiler) = find_c_compiler() else {
        // The delimiter scan above always runs; the compile check needs
        // a host compiler. CI (ubuntu-latest gcc, macos-latest clang)
        // always provides one.
        eprintln!(
            "skipping header C-compile check: no C compiler found (looked for $CC, cc, clang, gcc)"
        );
        return;
    };

    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "kestrel-header-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir for header compile test");
    let header = header_path();
    let header_str = header
        .to_str()
        .expect("header path is valid UTF-8")
        .replace('\\', "/")
        .replace('"', "");
    let main_c = dir.join("main.c");
    std::fs::write(
        &main_c,
        format!("#include \"{header_str}\"\nint main(void) {{ return 0; }}\n"),
    )
    .expect("write temp main.c");

    let output = Command::new(&compiler)
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-fsyntax-only"])
        .arg(&main_c)
        .output()
        .unwrap_or_else(|e| panic!("failed to run C compiler {compiler:?}: {e}"));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "kestrel.h does not compile as C ({compiler}):\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
