//! Advent of Code Day 15 dress rehearsal through the C API (issue #448).
//!
//! The Day 1 journey (#362, `aoc_capi_journey.rs`) drives the remote
//! workspace shuttle, the standalone Vim handle, and recorded task
//! output. This rehearsal covers the surfaces that journey does not,
//! the way the iPad shell will use them live:
//!
//! - a stub-`gradlew` Java/Gradle project executed by a real
//!   in-process `ExecManager` daemon (no network, no real Gradle):
//!   javac-style stderr becomes a located problem, the fix reruns
//!   green, and the run answer lands in the runner's stdout capture;
//! - the editor-embedded Vim bridge (`kestrel_editor_vim_*`): search
//!   motions, `:%s`, insert-mode typing, `u` / `<C-r>`, `:w` effects
//!   drained through `kestrel_editor_vim_effects`, `save_bytes` back
//!   to disk through the remote fs-write frame;
//! - `set_language` by path + KDL1 viewport frame decoding (Java
//!   keyword glyphs carry the Kestrel Night colour);
//! - a ~1 MiB `inputs/day15.txt`: `open_bytes` round-trip, viewport
//!   frames at the top and bottom of the file, project search hits;
//! - interactive-call timings (frame / Vim feed / undo), asserted
//!   under the 16 ms fuzz-budget the shell lives by.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};

use kestrel_capi::editor::*;
use kestrel_capi::remote::*;
use kestrel_capi::tasks::*;
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use kestrel_remote::DaemonFs;
use kestrel_remote_proto::{decode, encode, Request, Response};
use kestrel_render::encode::{decode as decode_frame, EncodedPrimitive};
use kestrel_theme::Theme;

/// Day 15 with two compile errors baked in: the `totl` typo and the
/// missing semicolon after `return totl` (line 21).
const DAY15_BROKEN: &str = r#"import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;

public final class Day15 {
    public static void main(String[] args) throws IOException {
        Path input = args.length > 0 ? Path.of(args[0]) : Path.of("inputs/day15.txt");
        String data = Files.readString(input);
        System.out.println("part 1: " + solve(data));
    }

    static long solve(String data) {
        long totl = 0;
        for (String token : data.trim().split("\\s+")) {
            if (token.isEmpty()) {
                continue;
            }
            long value = Long.parseLong(token);
            totl += value * value;
        }
        return totl
    }
}
"#;

/// The broken file's line numbers (1-based) the stub gradlew and the
/// recorded javac problem both anchor on.
const RETURN_LINE: usize = 21;

const BUILD_GRADLE: &str = r#"plugins {
    id 'application'
}

group = 'aoc'
version = '1.0'

repositories {
    mavenCentral()
}

application {
    mainClass = 'Day15'
}
"#;

/// Stub Gradle: while the typo is on disk it fails like `:compileJava`;
/// once fixed, `:run` prints the answers. No network, no Java needed.
/// Compiler output goes to stdout, like real Gradle (which re-emits
/// javac's stderr as its own output — the recorded stream in #362);
/// mixed-stream interleave robustness is covered deterministically
/// at the runner level by issue #465's regression test.
const STUB_GRADLEW: &str = r#"#!/bin/sh
if grep -q "totl" src/main/java/Day15.java; then
    line=$(grep -n "return totl" src/main/java/Day15.java | head -n 1 | cut -d: -f1)
    echo "> Task :compileJava FAILED"
    echo "$PWD/src/main/java/Day15.java:$line: error: ';' expected"
    echo "        return totl"
    echo "                   ^"
    echo "1 error"
    echo "FAILURE: Build failed with an exception."
    echo ""
    echo "* What went wrong:"
    echo "Execution failed for task ':compileJava'."
    echo "> Compilation failed; see the compiler error output for details."
    echo ""
    echo "BUILD FAILED in 1s"
    exit 1
fi
echo "> Task :run"
echo "part 1: 26049"
echo "part 2: 37435"
echo "BUILD SUCCESSFUL in 1s"
exit 0
"#;

/// The fixed Day15 exactly as the rehearsal's Vim edits leave it:
/// rehearsal comment line on top, `totl` renamed, `;` restored.
fn day15_expected() -> String {
    format!(
        "// Advent of Code day 15\n{}",
        DAY15_BROKEN
            .replace("totl", "total")
            .replace("return total\n", "return total;\n")
    )
}

/// `inputs/day15.txt`: deterministic ~1 MiB of numbers with a search
/// needle appended near the end. Returns (bytes, newline count).
fn day15_input() -> (Vec<u8>, usize) {
    let mut s = String::with_capacity((1 << 20) + 64);
    let mut i: u64 = 0;
    while s.len() < (1 << 20) {
        s.push_str(&format!(
            "{} {} {}\n",
            i.wrapping_mul(2654435761) % 100000,
            i.wrapping_mul(97) % 1000,
            i
        ));
        i += 1;
    }
    s.push_str("DAY15NEEDLE 424242\n");
    let newlines = s.bytes().filter(|b| *b == b'\n').count();
    (s.into_bytes(), newlines)
}

struct Fixture {
    root: PathBuf,
    root_str: String,
    day15_abs: String,
    input: Vec<u8>,
    input_newlines: usize,
}

fn fixture() -> Fixture {
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "kestrel-aoc-dress15-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let write = |rel: &str, s: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, s).unwrap();
        p
    };
    write("settings.gradle", "rootProject.name = 'aoc'\n");
    write("build.gradle", BUILD_GRADLE);
    let day = write("src/main/java/Day15.java", DAY15_BROKEN);
    let (input, input_newlines) = day15_input();
    let input_path = root.join("inputs/day15.txt");
    std::fs::create_dir_all(input_path.parent().unwrap()).unwrap();
    std::fs::write(&input_path, &input).unwrap();
    let gradlew = write("gradlew", STUB_GRADLEW);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let root_str = root.to_string_lossy().into_owned();
    Fixture {
        day15_abs: day.to_string_lossy().into_owned(),
        root,
        root_str,
        input,
        input_newlines,
    }
}

// ------------------------------------------------------------ FFI helpers

unsafe fn cs(s: &str) -> CString {
    CString::new(s).unwrap()
}

unsafe fn out_string(out: &KestrelString) -> String {
    if out.len == 0 || out.ptr.is_null() {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) };
    String::from_utf8_lossy(bytes).into_owned()
}

unsafe fn take(out: &KestrelString) -> String {
    let s = unsafe { out_string(out) };
    assert_eq!(unsafe { kestrel_string_free(out) }, KestrelStatus::Ok);
    s
}

unsafe fn take_bytes(out: &KestrelString) -> Vec<u8> {
    let b = if out.len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
    };
    assert_eq!(unsafe { kestrel_string_free(out) }, KestrelStatus::Ok);
    b
}

/// Packed `0xRRGGBBAA` for the Kestrel Night keyword style.
fn keyword_rgba() -> u32 {
    let c = Theme::kestrel_night().style_for("keyword").foreground;
    (u32::from(c.0) << 24) | (u32::from(c.1) << 16) | (u32::from(c.2) << 8) | u32::from(c.3)
}

fn glyphs_with_rgba(frame: &kestrel_render::encode::EncodedFrame, rgba: u32) -> usize {
    frame
        .primitives
        .iter()
        .map(|p| match p {
            EncodedPrimitive::GlyphRun {
                glyphs,
                rgba: run_rgba,
                ..
            } if *run_rgba == rgba => glyphs.len(),
            _ => 0,
        })
        .sum()
}

// ---------------------------------------------------------------- timings

#[derive(Default)]
struct Timings {
    rows: Vec<(&'static str, bool, Duration)>,
}

impl Timings {
    fn timed<T>(&mut self, label: &'static str, interactive: bool, f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let value = f();
        let elapsed = start.elapsed();
        eprintln!(
            "[aoc-dress] {label}: {:.3} ms{}",
            elapsed.as_secs_f64() * 1000.0,
            if interactive { " (interactive)" } else { "" }
        );
        self.rows.push((label, interactive, elapsed));
        value
    }

    fn assert_interactive(&self) {
        let mut worst = String::new();
        let mut worst_ms = 0.0f64;
        for (label, interactive, elapsed) in &self.rows {
            if !interactive {
                continue;
            }
            let ms = elapsed.as_secs_f64() * 1000.0;
            if ms > worst_ms {
                worst_ms = ms;
                worst = (*label).to_string();
            }
            assert!(
                *elapsed < Duration::from_millis(16),
                "interactive call `{label}` took {ms:.3} ms (>= 16 ms budget)"
            );
        }
        eprintln!("[aoc-dress] slowest interactive call: {worst} {worst_ms:.3} ms");
    }
}

// ---------------------------------------------------------- remote shuttle

struct Shuttle {
    ws: *mut KestrelRemoteWorkspace,
    daemon: DaemonFs,
    root_str: String,
    tx: std::sync::mpsc::SyncSender<Response>,
    rx: Receiver<Response>,
}

impl Shuttle {
    fn new(root: &Path) -> Self {
        let (tx, rx) = sync_channel::<Response>(256);
        Self {
            ws: unsafe { kestrel_remote_workspace_new() },
            daemon: DaemonFs::new([root.to_path_buf()]).unwrap(),
            root_str: root.to_string_lossy().into_owned(),
            tx,
            rx,
        }
    }

    fn feed_resp(&self, resp: &Response) -> Vec<serde_json::Value> {
        let frame = encode(resp);
        let mut effects = KestrelString::EMPTY;
        let st = unsafe {
            kestrel_remote_feed_frame(self.ws, frame.as_ptr(), frame.len(), &mut effects)
        };
        assert_eq!(st, KestrelStatus::Ok);
        let _ = unsafe { take(&effects) };
        self.drain()
    }

    fn drain(&self) -> Vec<serde_json::Value> {
        let mut events = Vec::new();
        loop {
            let mut out = KestrelString::EMPTY;
            match unsafe { kestrel_remote_next_event(self.ws, &mut out) } {
                KestrelStatus::Ok => {
                    let s = unsafe { take(&out) };
                    events.push(serde_json::from_str(&s).unwrap());
                }
                KestrelStatus::NoEvent => break,
                other => panic!("next_event {other:?}"),
            }
        }
        events
    }

    fn roundtrip(&self, frame: Vec<u8>, deadline: Duration) -> Vec<serde_json::Value> {
        let (req, _): (Request, usize) = decode(&frame).unwrap().unwrap();
        assert!(self.daemon.handle(&req, &self.tx), "daemon handles {req:?}");
        let mut events = Vec::new();
        let end = Instant::now() + deadline;
        loop {
            match self.rx.recv_timeout(Duration::from_millis(200)) {
                Ok(resp) => {
                    let terminal = resp.is_terminal();
                    events.extend(self.feed_resp(&resp));
                    if terminal {
                        break;
                    }
                }
                Err(_) => {
                    if Instant::now() > end {
                        break;
                    }
                    let more = self.drain();
                    if !more.is_empty() {
                        events.extend(more);
                        break;
                    }
                }
            }
        }
        events
    }

    fn hello(&self) {
        unsafe {
            let mut frame = KestrelString::EMPTY;
            assert_eq!(
                kestrel_remote_hello(
                    self.ws,
                    c"dress15".as_ptr(),
                    std::ptr::null(),
                    &mut frame,
                    std::ptr::null_mut()
                ),
                KestrelStatus::Ok
            );
            let (req, _): (Request, usize) = decode(&take_bytes(&frame)).unwrap().unwrap();
            for resp in kestrel_remote::handle(&req) {
                self.feed_resp(&resp);
            }
        }
    }

    fn search(&self, needle: &str) -> Vec<serde_json::Value> {
        unsafe {
            let mut frame = KestrelString::EMPTY;
            kestrel_remote_search(
                self.ws,
                cs(&self.root_str).as_ptr(),
                cs(needle).as_ptr(),
                0,
                1,
                std::ptr::null(),
                -1,
                &mut frame,
                std::ptr::null_mut(),
            );
            self.roundtrip(take_bytes(&frame), Duration::from_secs(15))
        }
    }
}

impl Drop for Shuttle {
    fn drop(&mut self) {
        unsafe { kestrel_remote_workspace_close(self.ws) };
    }
}

// ------------------------------------------------------------- task runner

fn runner_feed(runner: *mut KestrelTaskRunner, resp: &Response, now: u64) -> serde_json::Value {
    let frame = encode(resp);
    let mut fout = KestrelString::EMPTY;
    let mut effects = KestrelString::EMPTY;
    let st = unsafe {
        kestrel_task_runner_feed_frame(
            runner,
            frame.as_ptr(),
            frame.len(),
            now,
            &mut fout,
            &mut effects,
        )
    };
    assert_eq!(st, KestrelStatus::Ok, "feed_frame");
    let _ = unsafe { take_bytes(&fout) };
    serde_json::from_str(&unsafe { take(&effects) }).unwrap()
}

fn runner_problems(runner: *mut KestrelTaskRunner) -> serde_json::Value {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_task_runner_problems(runner, &mut out) },
        KestrelStatus::Ok
    );
    serde_json::from_str(&unsafe { take(&out) }).unwrap()
}

fn runner_summary(runner: *mut KestrelTaskRunner) -> serde_json::Value {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_task_runner_last_summary(runner, &mut out) },
        KestrelStatus::Ok
    );
    serde_json::from_str(&unsafe { take(&out) }).unwrap()
}

fn runner_output(runner: *mut KestrelTaskRunner) -> serde_json::Value {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_task_runner_output_text(runner, &mut out) },
        KestrelStatus::Ok
    );
    serde_json::from_str(&unsafe { take(&out) }).unwrap()
}

// -------------------------------------------------------------- editor vim

fn ed_text(ed: *mut KestrelEditor) -> String {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_editor_text(ed, &mut out) },
        KestrelStatus::Ok
    );
    unsafe { take(&out) }
}

fn ed_save_bytes(ed: *mut KestrelEditor) -> Vec<u8> {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_editor_save_bytes(ed, &mut out) },
        KestrelStatus::Ok
    );
    unsafe { take_bytes(&out) }
}

fn ed_vim_feed(ed: *mut KestrelEditor, notation: &str) -> String {
    assert_eq!(
        unsafe { kestrel_editor_vim_feed(ed, cs(notation).as_ptr()) },
        KestrelStatus::Ok,
        "vim feed {notation:?}"
    );
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_editor_vim_effects(ed, &mut out) },
        KestrelStatus::Ok
    );
    unsafe { take(&out) }
}

/// Types a `/pattern<CR>` search the way the shell receives it: one
/// feed per key event, each timed against the interactive budget.
/// (A single batch notation feed would sum one regex compile per
/// growing partial pattern — macro replay, not typing; see #466.)
fn feed_search(timings: &mut Timings, ed: *mut KestrelEditor, pattern: &str) {
    timings.timed("interactive vim search '/' key", true, || {
        ed_vim_feed(ed, "/");
    });
    for ch in pattern.chars() {
        let key = ch.to_string();
        timings.timed("interactive vim search keystroke", true, || {
            ed_vim_feed(ed, &key);
        });
    }
    timings.timed("interactive vim search <CR>", true, || {
        ed_vim_feed(ed, "<CR>");
    });
}

fn ed_vim_status(ed: *mut KestrelEditor) -> serde_json::Value {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_editor_vim_status(ed, &mut out) },
        KestrelStatus::Ok
    );
    serde_json::from_str(&unsafe { take(&out) }).unwrap()
}

fn ed_frame(
    ed: *mut KestrelEditor,
    first_row: usize,
    rows: usize,
) -> kestrel_render::encode::EncodedFrame {
    let mut blob = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_frame(ed, first_row, rows, 800.0, &mut blob) },
        KestrelStatus::Ok
    );
    let bytes = unsafe { std::slice::from_raw_parts(blob.ptr.cast::<u8>(), blob.len) };
    let frame = decode_frame(bytes).expect("frame blob decodes");
    assert_eq!(unsafe { kestrel_string_free(&blob) }, KestrelStatus::Ok);
    frame
}

fn ed_selection_head_utf16(ed: *mut KestrelEditor) -> usize {
    let (mut anchor, mut head) = (0usize, 0usize);
    assert_eq!(
        unsafe { kestrel_editor_selection_utf16(ed, &mut anchor, &mut head) },
        KestrelStatus::Ok
    );
    head
}

/// Drains editor events the way the shell's per-frame poll does,
/// freeing every message/path. Returns the drained kinds' counts.
fn ed_drain_events(ed: *mut KestrelEditor) -> usize {
    let mut drained = 0;
    loop {
        let mut ev: KestrelEvent = unsafe { std::mem::zeroed() };
        match unsafe { kestrel_editor_next_event(ed, &mut ev) } {
            KestrelStatus::Ok => {
                assert_eq!(
                    unsafe { kestrel_string_free(&ev.message) },
                    KestrelStatus::Ok
                );
                assert_eq!(unsafe { kestrel_string_free(&ev.path) }, KestrelStatus::Ok);
                drained += 1;
            }
            KestrelStatus::NoEvent => break,
            other => panic!("next_event {other:?}"),
        }
    }
    drained
}

/// Char/UTF-16 offset (ASCII fixture) where 1-based line `line1`
/// starts.
fn line_start(text: &str, line1: usize) -> usize {
    text.split_inclusive('\n')
        .take(line1 - 1)
        .map(|l| l.len())
        .sum()
}

// --------------------------------------------------------------------- main

#[test]
fn aoc_day15_dress_rehearsal() {
    let fx = fixture();
    let mut timings = Timings::default();
    let sh = Shuttle::new(&fx.root);
    sh.hello();

    // --- open folder + open file + project search (remote frames) ---
    unsafe {
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_list(
            sh.ws,
            cs(&fx.root_str).as_ptr(),
            0,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(5));
        let names: Vec<&str> = ev[0]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        for expected in [
            "settings.gradle",
            "build.gradle",
            "gradlew",
            "src",
            "inputs",
        ] {
            assert!(names.contains(&expected), "{expected} in {names:?}");
        }

        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_read(
            sh.ws,
            cs(&fx.day15_abs).as_ptr(),
            -1,
            -1,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(5));
        assert_eq!(ev[0]["kind"], "fs_read");
        assert_eq!(ev[0]["data"], DAY15_BROKEN);
    }

    // Project search before the fix: the typo in Day15.java (3 hits;
    // the stub gradlew script also mentions it, so count per-file) and
    // the needle inside the ~1 MiB input.
    let totl_before = sh.search("totl");
    let hits: Vec<&serde_json::Value> = totl_before
        .iter()
        .filter(|e| e["kind"] == "search_hit")
        .collect();
    let day15_hits = hits
        .iter()
        .filter(|h| h["hit"]["path"].as_str().unwrap().ends_with("Day15.java"))
        .count();
    assert_eq!(
        day15_hits, 3,
        "totl hits in Day15.java before fix: {hits:?}"
    );
    let needle_hits: Vec<serde_json::Value> = sh
        .search("DAY15NEEDLE")
        .iter()
        .filter(|e| e["kind"] == "search_hit")
        .cloned()
        .collect();
    assert_eq!(needle_hits.len(), 1, "needle hits: {needle_hits:?}");
    assert!(needle_hits[0]["hit"]["path"]
        .as_str()
        .unwrap()
        .ends_with("inputs/day15.txt"));

    // --- one-shot javac problem parse (absolute-path form) ---
    unsafe {
        let javac = format!(
            "{path}:{line}: error: ';' expected\n        return totl\n                   ^\n1 error\n",
            path = fx.day15_abs,
            line = RETURN_LINE
        );
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_tasks_parse_problems(cs(&javac).as_ptr(), &mut out),
            KestrelStatus::Ok
        );
        let problems: serde_json::Value = serde_json::from_str(&take(&out)).unwrap();
        let located: Vec<&serde_json::Value> = problems
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| !p["file"].is_null())
            .collect();
        assert_eq!(located.len(), 1, "{problems:?}");
        assert_eq!(located[0]["line"], RETURN_LINE);
        assert!(located[0]["message"]
            .as_str()
            .unwrap()
            .contains("';' expected"));
    }

    // --- stub gradle, broken tree: real exec through the daemon ---
    #[cfg(unix)]
    unsafe {
        let (tx, rx) = sync_channel::<Response>(1024);
        let roots = std::sync::Arc::new(kestrel_remote::RootSet::new([fx.root.clone()]).unwrap());
        let exec = kestrel_remote::ExecManager::with_roots(tx.clone(), roots);
        let runner = kestrel_task_runner_new();
        assert!(!runner.is_null());
        let mut now = 10_000u64;
        let run_stub = |label: &str, first: bool, now: &mut u64| {
            let mut frame = KestrelString::EMPTY;
            let mut id = 0u64;
            let st = if first {
                let spec = r#"{"label":"Java: Run (Gradle)","command":"./gradlew","args":["run","-Pday=15"]}"#;
                kestrel_task_runner_start_task(
                    runner,
                    cs(spec).as_ptr(),
                    cs(&fx.root_str).as_ptr(),
                    cs("src/main/java/Day15.java").as_ptr(),
                    -1,
                    *now,
                    &mut frame,
                    &mut id,
                )
            } else {
                kestrel_task_runner_rerun_last(runner, *now, &mut frame, &mut id)
            };
            assert_eq!(st, KestrelStatus::Ok, "start {label}");
            let (req, _): (Request, usize) = decode(&take_bytes(&frame)).unwrap().unwrap();
            assert!(exec.handle(&req), "exec manager handles {label}");
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut finished = false;
            while Instant::now() < deadline && !finished {
                if let Ok(resp) = rx.recv_timeout(Duration::from_secs(5)) {
                    *now += 100;
                    let effects = runner_feed(runner, &resp, *now);
                    if effects["outcome"] == "finished" {
                        finished = true;
                    }
                }
            }
            assert!(finished, "{label} finished within deadline");
        };

        run_stub("broken", true, &mut now);
        assert_eq!(runner_summary(runner)["exit_code"], 1);
        let problems = runner_problems(runner);
        let located: Vec<&serde_json::Value> = problems
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| !p["file"].is_null())
            .collect();
        assert_eq!(located.len(), 1, "stub javac problems: {problems:?}");
        assert!(located[0]["file"]
            .as_str()
            .unwrap()
            .ends_with("src/main/java/Day15.java"));
        assert_eq!(located[0]["line"], RETURN_LINE);

        // --- editor: open Day15, language by path, viewport highlights ---
        let ed = timings.timed("open_bytes Day15.java", false, || {
            kestrel_editor_open_bytes(DAY15_BROKEN.as_ptr(), DAY15_BROKEN.len())
        });
        assert!(!ed.is_null());

        let plain = timings.timed("interactive frame Day15 (no language)", true, || {
            ed_frame(ed, 0, 40)
        });
        assert_eq!(
            glyphs_with_rgba(&plain, keyword_rgba()),
            0,
            "no keyword colours before set_language"
        );

        timings.timed("set_language(path Day15.java)", false, || {
            assert_eq!(
                kestrel_editor_set_language(ed, cs(&fx.day15_abs).as_ptr()),
                KestrelStatus::Ok
            );
        });
        // Highlights may land asynchronously (background reparse,
        // #455): the shell redraws per frame, so poll frames until
        // the viewport carries keyword colours.
        let mut pink;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let frame = timings.timed("interactive frame Day15 (Java highlights)", true, || {
                ed_frame(ed, 0, 40)
            });
            pink = glyphs_with_rgba(&frame, keyword_rgba());
            if pink >= 16 || Instant::now() > deadline {
                break;
            }
        }
        assert!(pink >= 16, "Java keywords coloured in viewport: {pink}");

        // --- editor: the ~1 MiB input through the same surface ---
        let input_ed = timings.timed("open_bytes day15.txt (~1 MiB)", false, || {
            kestrel_editor_open_bytes(fx.input.as_ptr(), fx.input.len())
        });
        assert!(!input_ed.is_null());
        assert_eq!(
            kestrel_editor_len_utf16(input_ed),
            fx.input.len(),
            "ASCII input: UTF-16 length equals byte length"
        );
        assert_eq!(
            kestrel_editor_set_language(input_ed, cs("inputs/day15.txt").as_ptr()),
            KestrelStatus::Ok,
            "plain-text input clears to no language (#469; was pinned InvalidArgument in #448)"
        );
        let top = timings.timed("interactive frame input top", true, || {
            ed_frame(input_ed, 0, 40)
        });
        assert!(glyphs_with_rgba(&top, keyword_rgba()) == 0);
        let last_start = fx.input_newlines.saturating_sub(20);
        let bottom = timings.timed("interactive frame input bottom", true, || {
            ed_frame(input_ed, last_start, 40)
        });
        let bottom_glyphs: usize = bottom
            .primitives
            .iter()
            .map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, .. } => glyphs.len(),
                _ => 0,
            })
            .sum();
        assert!(bottom_glyphs > 0, "bottom viewport paints glyphs");
        let roundtrip = timings.timed("save_bytes day15.txt (~1 MiB)", false, || {
            ed_save_bytes(input_ed)
        });
        assert_eq!(roundtrip, fx.input, "1 MiB save round-trips byte-exact");
        assert_eq!(kestrel_editor_close(input_ed), KestrelStatus::Ok);

        // --- editor Vim: motions, search, fix, insert, undo, :w ---
        assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
        assert_eq!(
            kestrel_editor_vim_set_filename(ed, cs(&fx.day15_abs).as_ptr()),
            KestrelStatus::Ok
        );

        timings.timed("interactive vim gg", true, || {
            ed_vim_feed(ed, "gg");
        });
        feed_search(&mut timings, ed, "return totl");
        let head = ed_selection_head_utf16(ed);
        let (lo, hi) = (
            line_start(DAY15_BROKEN, RETURN_LINE),
            line_start(DAY15_BROKEN, RETURN_LINE) + 12,
        );
        assert!(
            (lo..hi).contains(&head),
            "search lands on the return line: head={head} in {lo}..{hi}"
        );
        assert_eq!(ed_vim_status(ed)["mode"], "normal");

        timings.timed("interactive vim :%s/totl/total/g", true, || {
            ed_vim_feed(ed, ":%s/totl/total/g<CR>");
        });
        let text = ed_text(ed);
        assert!(!text.contains("totl"), "{text}");
        assert!(text.contains("return total\n"), "semicolon still missing");

        feed_search(&mut timings, ed, "return total");
        timings.timed("interactive vim A;<Esc>", true, || {
            ed_vim_feed(ed, "A;<Esc>");
        });
        assert!(ed_text(ed).contains("return total;"));

        timings.timed("interactive vim O comment (insert)", true, || {
            ed_vim_feed(ed, "ggO// Advent of Code day 15<Esc>");
        });
        assert!(ed_text(ed).starts_with("// Advent of Code day 15\n"));
        assert_eq!(ed_vim_status(ed)["modified"], true);

        timings.timed("interactive vim u", true, || {
            ed_vim_feed(ed, "u");
        });
        assert!(
            !ed_text(ed).starts_with("// Advent"),
            "undo removes the inserted comment line"
        );
        timings.timed("interactive vim <C-r>", true, || {
            ed_vim_feed(ed, "<C-r>");
        });
        assert!(ed_text(ed).starts_with("// Advent of Code day 15\n"));

        let effects = timings.timed("interactive vim :w<CR>", true, || ed_vim_feed(ed, ":w<CR>"));
        assert!(
            effects.contains("\"write\""),
            ":w surfaces write: {effects}"
        );
        assert_eq!(
            ed_vim_status(ed)["modified"],
            false,
            ":w clears modified on the editor path"
        );
        let drained = ed_drain_events(ed);
        assert!(drained >= 1, "buffer-changed events queued for the shell");

        // Shell writes the buffer back through the remote fs frame.
        let saved = ed_save_bytes(ed);
        assert_eq!(saved, day15_expected().as_bytes());
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_write(
            sh.ws,
            cs(&fx.day15_abs).as_ptr(),
            cs(std::str::from_utf8(&saved).unwrap()).as_ptr(),
            1,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(5));
        assert_eq!(ev[0]["kind"], "ack");
        assert_eq!(
            std::fs::read(&fx.day15_abs).unwrap(),
            day15_expected().as_bytes()
        );
        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

        // --- stub gradle, fixed tree: green + answer on stdout ---
        run_stub("green", false, &mut now);
        assert_eq!(runner_summary(runner)["exit_code"], 0);
        assert_eq!(runner_problems(runner).as_array().unwrap().len(), 0);
        let output = runner_output(runner);
        assert!(
            output["stdout"].as_str().unwrap().contains("part 1: 26049"),
            "{output:?}"
        );
        kestrel_task_runner_close(runner);
    }

    // Post-fix project search is clean in the Java source (the stub
    // script still contains the literal).
    let totl_after = sh.search("totl");
    let hits: Vec<&serde_json::Value> = totl_after
        .iter()
        .filter(|e| e["kind"] == "search_hit")
        .collect();
    let day15_hits = hits
        .iter()
        .filter(|h| h["hit"]["path"].as_str().unwrap().ends_with("Day15.java"))
        .count();
    assert_eq!(day15_hits, 0, "totl hits in Day15.java after fix");

    timings.assert_interactive();
    let _ = std::fs::remove_dir_all(&fx.root);
}

/// Undo/Redo commands while Vim is enabled (issue #467, fixed by
/// the stacked follow-up): `KestrelCommand::Undo` routes through
/// the bridge as `u`, so the text restores *and* Vim's redo stack
/// survives for a following `<C-r>`. Pre-fix this pinned the
/// divergence (editor-tree undo + bridge reseed silently discarded
/// the redo stack).
#[test]
fn aoc_editor_vim_undo_command_routes_through_bridge() {
    unsafe {
        let ed = kestrel_editor_open(c"one two three\n".as_ptr());
        assert!(!ed.is_null());
        assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);

        ed_vim_feed(ed, "dw");
        assert_eq!(ed_text(ed), "two three\n");
        ed_vim_feed(ed, "dw");
        assert_eq!(ed_text(ed), "three\n");

        // Command Undo while Vim is enabled routes through the
        // bridge as `u` (issue #467).
        assert_eq!(
            kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
            KestrelStatus::Ok
        );
        assert_eq!(ed_text(ed), "two three\n", "command undo restores text");

        // The Vim redo stack survived: `<C-r>` redoes the second `dw`.
        ed_vim_feed(ed, "<C-r>");
        assert_eq!(ed_text(ed), "three\n", "Vim redo survives command undo");

        // And command Redo routes through the bridge as `<C-r>`.
        assert_eq!(
            kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
            KestrelStatus::Ok
        );
        assert_eq!(
            kestrel_editor_handle_command(ed, KestrelCommand::Redo.as_i32(), std::ptr::null()),
            KestrelStatus::Ok
        );
        assert_eq!(ed_text(ed), "three\n");

        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }
}
