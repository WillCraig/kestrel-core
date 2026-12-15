//! Advent of Code day-in-the-life through the C API (issue #362).
//!
//! Drives a realistic flat Groovy-DSL Java/Gradle AoC project —
//! `settings.gradle`, `build.gradle`, `src/main/java/DayNN.java`,
//! `src/test/java/DayNNTest.java`, `inputs/dayNN.txt` — through the
//! exact surfaces the iPad shell uses:
//!
//! - open folder / open file / project search / save via the remote
//!   workspace frames (`kestrel_remote_*`) shuttled through a real
//!   in-process `DaemonFs`, the way the shell's frame bridge does;
//! - Vim editing via the standalone `kestrel_vim_*` handle with the
//!   shipped ideavimrc loaded, filename set, `:w` handled through
//!   the effects JSON (the shell's `VimBridge` loop);
//! - the test-expectation fix via the editor C API;
//! - Gradle test/run tasks via `kestrel_task_runner_*`, replaying
//!   recorded real-Gradle (8.10.2) output frames split mid-token.
//!
//! The hermetic tests assert the located problems the shell shows
//! the user for each failure shape (javac error, JUnit short-format
//! failure). `aoc_real_gradle_journey` is the same flow against a
//! real Gradle binary and stays ignored unless `KESTREL_GRADLE_BIN`
//! points at one.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};

use kestrel_capi::editor::*;
use kestrel_capi::remote::*;
use kestrel_capi::tasks::*;
use kestrel_capi::vim::*;
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use kestrel_remote::DaemonFs;
use kestrel_remote_proto::{decode, encode, Request, Response};

/// Day 1 with two compile errors baked in: the `totl` typo (used
/// before the `total` declaration line below it) and the missing
/// semicolon after `return totl` (line 21).
const DAY01_BROKEN: &str = r#"import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;

public final class Day01 {
    public static void main(String[] args) throws IOException {
        Path input = args.length > 0 ? Path.of(args[0]) : Path.of("inputs/day01.txt");
        String data = Files.readString(input);
        System.out.println("part 1: " + solve(data));
    }

    static int solve(String data) {
        int totl = 0;
        for (String token : data.trim().split("\\s+")) {
            if (token.isEmpty()) {
                continue;
            }
            int value = Integer.parseInt(token);
            totl += value;
        }
        return totl
    }
}
"#;

/// The JUnit expectation is wrong on purpose: part 1 of `"42\n"` is
/// 42, not 41 (the assertion is line 8 of the file).
const DAY01_TEST: &str = r#"import static org.junit.jupiter.api.Assertions.assertEquals;

import org.junit.jupiter.api.Test;

class Day01Test {
    @Test
    void part1() {
        assertEquals(41, Day01.solve("42\n"));
    }

    @Test
    void part2IgnoresBlankTokens() {
        assertEquals(3, Day01.solve("1 2"));
    }
}
"#;

/// Flat Groovy DSL: no package directories, the day selected with
/// `-Pday`, JUnit 5 on the test classpath. Mirrors the project the
/// discovery probe drove against real Gradle 8.10.2.
const BUILD_GRADLE: &str = r#"plugins {
    id 'application'
}

group = 'aoc'
version = '1.0'

description = 'Advent of Code solutions'

repositories {
    mavenCentral()
}

dependencies {
    testImplementation 'org.junit.jupiter:junit-jupiter:5.10.2'
}

def day = providers.gradleProperty('day').orNull

application {
    mainClass = day ? "Day${day.padLeft(2, '0')}" : 'Day01'
}

tasks.named('test') {
    useJUnitPlatform()
}
"#;

/// The fixed Day01: `totl` → `total` everywhere, `;` restored.
fn day01_fixed() -> String {
    DAY01_BROKEN
        .replace("totl", "total")
        .replace("return total\n", "return total;\n")
}

/// Writes the fixture project into a fresh temp directory.
fn fixture(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "kestrel-aoc-journey-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let write = |rel: &str, s: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, s).unwrap();
    };
    write("settings.gradle", "rootProject.name = 'aoc'\n");
    write("build.gradle", BUILD_GRADLE);
    write("src/main/java/Day01.java", DAY01_BROKEN);
    write(
        "src/main/java/Day02.java",
        "final class Day02 { static int solve(String d) { return 0; } }\n",
    );
    write("src/test/java/Day01Test.java", DAY01_TEST);
    write("inputs/day01.txt", "42\n17\n");
    write("inputs/day02.txt", "1\n2\n3\n");
    write(".gitignore", "build/\n.gradle/\n");
    root
}

unsafe fn cs(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// Reads (without freeing) a core-owned out-string. Empty outs may
/// carry a null pointer, so the length guard comes first.
unsafe fn out_string(out: &KestrelString) -> String {
    if out.len == 0 || out.ptr.is_null() {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// Reads and frees a core-owned out-string.
unsafe fn take(out: &KestrelString) -> String {
    let s = unsafe { out_string(out) };
    assert_eq!(unsafe { kestrel_string_free(out) }, KestrelStatus::Ok);
    s
}

/// Takes an out-string's bytes and frees it (frame payloads).
unsafe fn take_bytes(out: &KestrelString) -> Vec<u8> {
    let b = if out.len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
    };
    assert_eq!(unsafe { kestrel_string_free(out) }, KestrelStatus::Ok);
    b
}

// ---------------------------------------------------------- remote shuttle

/// A remote workspace handle whose builder frames shuttle through a
/// real in-process `DaemonFs`, exactly as the shell's bridge shuttles
/// them to the daemon and feeds replies back.
struct Shuttle {
    ws: *mut KestrelRemoteWorkspace,
    daemon: DaemonFs,
    tx: std::sync::mpsc::SyncSender<Response>,
    rx: Receiver<Response>,
}

impl Shuttle {
    fn new(root: &Path) -> Self {
        let (tx, rx) = sync_channel::<Response>(256);
        Self {
            ws: unsafe { kestrel_remote_workspace_new() },
            daemon: DaemonFs::new([root.to_path_buf()]).unwrap(),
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

    /// Runs one builder frame through the daemon and feeds every
    /// reply back into the workspace handle.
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
}

impl Drop for Shuttle {
    fn drop(&mut self) {
        unsafe { kestrel_remote_workspace_close(self.ws) };
    }
}

/// Open folder → open file → project search → save, over remote frames.
#[test]
fn aoc_remote_open_search_save_journey() {
    let root = fixture("remote");
    let root_str = root.to_string_lossy().into_owned();
    let sh = Shuttle::new(&root);
    unsafe {
        // Hello handshake (the shell does this at connect time);
        // DaemonFs does not serve Hello, so shuttle it through the
        // pure protocol fallback like the daemon's accept loop does.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            kestrel_remote_hello(
                sh.ws,
                c"journey".as_ptr(),
                std::ptr::null(),
                &mut frame,
                std::ptr::null_mut()
            ),
            KestrelStatus::Ok
        );
        let (req, _): (Request, usize) = decode(&take_bytes(&frame)).unwrap().unwrap();
        for resp in kestrel_remote::handle(&req) {
            sh.feed_resp(&resp);
        }

        // Open folder: root listing shows the Gradle project shape.
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_list(
            sh.ws,
            cs(&root_str).as_ptr(),
            0,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(5));
        assert_eq!(ev[0]["kind"], "fs_list");
        let names: Vec<&str> = ev[0]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        for expected in ["settings.gradle", "build.gradle", "src", "inputs"] {
            assert!(names.contains(&expected), "{expected} in {names:?}");
        }

        // Drill into the Java source dir.
        let java_dir = format!("{root_str}/src/main/java");
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_list(
            sh.ws,
            cs(&java_dir).as_ptr(),
            1,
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
        assert!(names.contains(&"Day01.java"), "{names:?}");
        assert!(names.contains(&"Day02.java"), "{names:?}");

        // Open file: the broken Day01 comes back verbatim.
        let day = format!("{root_str}/src/main/java/Day01.java");
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_read(
            sh.ws,
            cs(&day).as_ptr(),
            -1,
            -1,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(5));
        assert_eq!(ev[0]["kind"], "fs_read");
        assert_eq!(ev[0]["data"], DAY01_BROKEN);

        // Project search: the typo, then `solve` through a *.java glob.
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_search(
            sh.ws,
            cs(&root_str).as_ptr(),
            c"totl".as_ptr(),
            0,
            1,
            std::ptr::null(),
            -1,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(10));
        let hits: Vec<&serde_json::Value> =
            ev.iter().filter(|e| e["kind"] == "search_hit").collect();
        assert_eq!(hits.len(), 3, "totl hits: {ev:?}");
        assert!(hits
            .iter()
            .all(|h| h["hit"]["path"].as_str().unwrap().ends_with("Day01.java")));

        let mut frame = KestrelString::EMPTY;
        kestrel_remote_search(
            sh.ws,
            cs(&root_str).as_ptr(),
            c"solve".as_ptr(),
            0,
            1,
            c"*.java".as_ptr(),
            -1,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(10));
        let hits: Vec<&serde_json::Value> =
            ev.iter().filter(|e| e["kind"] == "search_hit").collect();
        assert!(
            hits.iter()
                .any(|h| h["hit"]["path"].as_str().unwrap().ends_with("Day01.java")),
            "solve hits: {ev:?}"
        );
        assert!(hits
            .iter()
            .all(|h| h["hit"]["path"].as_str().unwrap().ends_with(".java")));

        // Save: atomic write of the fixed file lands byte-exact.
        let fixed = day01_fixed();
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_write(
            sh.ws,
            cs(&day).as_ptr(),
            cs(&fixed).as_ptr(),
            1,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(5));
        assert_eq!(ev[0]["kind"], "ack");
        assert_eq!(std::fs::read_to_string(&day).unwrap(), fixed);

        // A new day file in an existing directory saves fine.
        let day03 = format!("{root_str}/src/main/java/Day03.java");
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_write(
            sh.ws,
            cs(&day03).as_ptr(),
            c"final class Day03 {}\n".as_ptr(),
            1,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(5));
        assert_eq!(ev[0]["kind"], "ack");
        assert!(Path::new(&day03).exists());

        // Protocol v1 has no mkdir: writing into a missing directory
        // is a located `not_found` error, not a silent create.
        let nested = format!("{root_str}/src/main/java/aoc/Day03.java");
        let mut frame = KestrelString::EMPTY;
        kestrel_remote_fs_write(
            sh.ws,
            cs(&nested).as_ptr(),
            c"x\n".as_ptr(),
            1,
            &mut frame,
            std::ptr::null_mut(),
        );
        let ev = sh.roundtrip(take_bytes(&frame), Duration::from_secs(5));
        assert!(
            ev.iter()
                .any(|e| e["kind"] == "error" && e["code"] == "not_found"),
            "missing-dir write: {ev:?}"
        );
        assert!(!Path::new(&nested).exists());
    }
    let _ = std::fs::remove_dir_all(&root);
}

// ------------------------------------------------------------- standalone vim

fn vim_feed(vim: *mut KestrelVim, notation: &str) -> String {
    let mut out = KestrelString::EMPTY;
    let st = unsafe { kestrel_vim_feed(vim, cs(notation).as_ptr(), &mut out) };
    assert_eq!(st, KestrelStatus::Ok, "feed {notation:?}");
    unsafe { take(&out) }
}

fn vim_feed_at(vim: *mut KestrelVim, notation: &str, at: u64) -> String {
    let mut out = KestrelString::EMPTY;
    let st = unsafe { kestrel_vim_feed_at(vim, cs(notation).as_ptr(), at, &mut out) };
    assert_eq!(st, KestrelStatus::Ok, "feed_at {notation:?}");
    unsafe { take(&out) }
}

fn vim_text(vim: *const KestrelVim) -> String {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_vim_text(vim, &mut out) },
        KestrelStatus::Ok
    );
    unsafe { take(&out) }
}

fn vim_status(vim: *const KestrelVim) -> serde_json::Value {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_vim_status(vim, &mut out) },
        KestrelStatus::Ok
    );
    serde_json::from_str(&unsafe { take(&out) }).unwrap()
}

/// The shell's vim loop: shipped ideavimrc → set filename → fix the
/// file in Vim → `:w` surfaces a write effect the shell acts on.
#[test]
fn aoc_standalone_vim_fix_save_journey() {
    unsafe {
        let vim = kestrel_vim_new(cs(DAY01_BROKEN).as_ptr());
        assert!(!vim.is_null());
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_vim_load_shipped_ideavimrc(vim, &mut out),
            KestrelStatus::Ok
        );
        assert_eq!(take(&out), "[]", "shipped ideavimrc loads clean");
        assert_eq!(
            kestrel_vim_set_filename(vim, c"/aoc/src/main/java/Day01.java".as_ptr()),
            KestrelStatus::Ok
        );

        // Rename the typo everywhere, then fix the missing semicolon.
        vim_feed(vim, ":%s/totl/total/g<CR>");
        vim_feed(vim, "/return total<CR>");
        vim_feed(vim, "A;<Esc>");
        let text = vim_text(vim);
        assert!(text.contains("return total;"), "{text}");
        assert!(!text.contains("totl"), "{text}");
        assert_eq!(vim_status(vim)["modified"], true);

        // `:w` reports the write through effects and clears modified.
        let effects = vim_feed(vim, ":w<CR>");
        let effects: serde_json::Value = serde_json::from_str(&effects).unwrap();
        assert!(
            effects
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "write"),
            "{effects:?}"
        );
        assert_eq!(vim_status(vim)["modified"], false);

        // Your ideavimrc's `jj` escape: two j presses 100 ms apart
        // (timeoutlen=500 from the shipped config) must leave insert
        // mode without inserting anything, on the timed feed.
        let before = vim_text(vim);
        vim_feed_at(vim, "i", 1_000);
        vim_feed_at(vim, "j", 1_100);
        vim_feed_at(vim, "j", 1_200);
        assert_eq!(vim_status(vim)["mode"], "normal");
        assert_eq!(vim_text(vim), before);

        // commentstring derivation from the .java filename: gcc toggles.
        vim_feed(vim, "gg");
        vim_feed(vim, "gcc");
        assert!(vim_text(vim).starts_with("// "), "{}", vim_text(vim));
        vim_feed(vim, "gcc");
        assert!(!vim_text(vim).starts_with("// "));

        // An external edit synced in via set_text does not lose the
        // `jj` mapping (the shell syncs on every editor change).
        let diverged = vim_text(vim).replace("total", "sum");
        assert_eq!(
            kestrel_vim_set_text(vim, cs(&diverged).as_ptr(), 0),
            KestrelStatus::Ok
        );
        vim_feed_at(vim, "i", 5_000);
        vim_feed_at(vim, "j", 5_100);
        vim_feed_at(vim, "j", 5_200);
        assert_eq!(vim_status(vim)["mode"], "normal");
        assert!(!vim_text(vim).contains("jj"));

        // Leader and chord mappings from the shipped config dispatch
        // command effects the shell routes.
        let effects = vim_feed(vim, " ff");
        assert!(effects.contains("finder.show"), "{effects}");
        let effects = vim_feed(vim, "<C-s>");
        assert!(effects.contains("editor.saveAll"), "{effects}");

        assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
    }
}

// ---------------------------------------------------------------- editor fix

/// The test-expectation fix through the editor C API, replacing the
/// selected `41` with `42` in UTF-16 selection coordinates.
#[test]
fn aoc_editor_fix_test_expectation() {
    unsafe {
        let ed = kestrel_editor_open(cs(DAY01_TEST).as_ptr());
        assert!(!ed.is_null());
        let at = DAY01_TEST.find("assertEquals(41").unwrap() + "assertEquals(".len();
        assert_eq!(
            kestrel_editor_set_selection_utf16(ed, at, at + 2),
            KestrelStatus::Ok
        );
        assert_eq!(
            kestrel_editor_insert_text(ed, c"42".as_ptr()),
            KestrelStatus::Ok
        );
        let mut out = KestrelString::EMPTY;
        assert_eq!(kestrel_editor_text(ed, &mut out), KestrelStatus::Ok);
        let text = take(&out);
        assert!(text.contains("assertEquals(42,"), "{text}");
        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }
}

// ------------------------------------------------------------------- task runner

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

/// Recorded real-Gradle output replayed through the task runner:
/// javac failure → JUnit short-format failure → green → `run`.
#[test]
fn aoc_task_runner_recorded_journey() {
    unsafe {
        let runner = kestrel_task_runner_new();
        assert!(!runner.is_null());
        let spec = r#"{"label":"Java: Test (Gradle)","command":"./gradlew","args":["test"],"group":"test"}"#;
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        assert_eq!(
            kestrel_task_runner_start_task(
                runner,
                cs(spec).as_ptr(),
                c"/aoc".as_ptr(),
                cs("src/main/java/Day01.java").as_ptr(),
                -1,
                1_000,
                &mut frame,
                &mut id,
            ),
            KestrelStatus::Ok
        );
        // The start frame is a well-formed Exec for ./gradlew test.
        let (req, _): (Request, usize) = decode(&take_bytes(&frame)).unwrap().unwrap();
        match req {
            Request::Exec { program, args, .. } => {
                assert_eq!(program, "./gradlew");
                assert_eq!(args, ["test"]);
            }
            other => panic!("expected Exec request, got {other:?}"),
        }

        // javac failure, split mid-token across two Output frames.
        let javac = "> Task :compileJava FAILED\n/aoc/src/main/java/Day01.java:21: error: ';' expected\n        return totl\n                   ^\n1 error\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Compilation failed; see the compiler error output for details.\n\nBUILD FAILED in 6s\n";
        let half = javac.len() / 2;
        runner_feed(
            runner,
            &Response::Output {
                id,
                stream: kestrel_remote_proto::Stream::Stdout,
                data: javac[..half].into(),
            },
            1_100,
        );
        runner_feed(
            runner,
            &Response::Output {
                id,
                stream: kestrel_remote_proto::Stream::Stdout,
                data: javac[half..].into(),
            },
            1_200,
        );
        let effects = runner_feed(runner, &Response::Exit { id, code: 1 }, 1_300);
        assert_eq!(effects["outcome"], "finished");
        assert_eq!(effects["summary"]["exit_code"], 1);
        assert_eq!(effects["summary"]["succeeded"], false);

        let problems = runner_problems(runner);
        let located: Vec<&serde_json::Value> = problems
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| !p["file"].is_null())
            .collect();
        assert_eq!(located.len(), 1, "{problems:?}");
        assert!(located[0]["file"]
            .as_str()
            .unwrap()
            .ends_with("src/main/java/Day01.java"));
        assert_eq!(located[0]["line"], 21);
        assert!(located[0]["message"]
            .as_str()
            .unwrap()
            .contains("';' expected"));

        // Rerun: the JUnit short console format anchors at the
        // assertion line (issue #357).
        let mut frame = KestrelString::EMPTY;
        let mut id2 = 0u64;
        assert_eq!(
            kestrel_task_runner_rerun_last(runner, 2_000, &mut frame, &mut id2),
            KestrelStatus::Ok
        );
        let _ = take_bytes(&frame);
        let junit = "> Task :test FAILED\n\nDay01Test > part1() FAILED\n    org.opentest4j.AssertionFailedError at Day01Test.java:8\n\n2 tests completed, 1 failed\n\n* What went wrong:\nExecution failed for task ':test'.\n";
        runner_feed(
            runner,
            &Response::Output {
                id: id2,
                stream: kestrel_remote_proto::Stream::Stdout,
                data: junit.into(),
            },
            2_100,
        );
        runner_feed(runner, &Response::Exit { id: id2, code: 1 }, 2_200);
        let problems = runner_problems(runner);
        let located: Vec<&serde_json::Value> = problems
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| !p["file"].is_null())
            .collect();
        assert_eq!(located.len(), 1, "{problems:?}");
        assert_eq!(located[0]["file"], "Day01Test.java");
        assert_eq!(located[0]["line"], 8);
        assert!(located[0]["message"]
            .as_str()
            .unwrap()
            .contains("AssertionFailedError"));

        // Rerun green.
        let mut frame = KestrelString::EMPTY;
        let mut id3 = 0u64;
        assert_eq!(
            kestrel_task_runner_rerun_last(runner, 3_000, &mut frame, &mut id3),
            KestrelStatus::Ok
        );
        let _ = take_bytes(&frame);
        runner_feed(
            runner,
            &Response::Output {
                id: id3,
                stream: kestrel_remote_proto::Stream::Stdout,
                data: "> Task :test\n\nBUILD SUCCESSFUL in 4s\n".into(),
            },
            3_100,
        );
        let effects = runner_feed(runner, &Response::Exit { id: id3, code: 0 }, 3_200);
        assert_eq!(effects["summary"]["succeeded"], true);
        assert_eq!(runner_summary(runner)["exit_code"], 0);
        assert_eq!(runner_problems(runner).as_array().unwrap().len(), 0);

        // The run task's stdout is the answer the user reads.
        let run_spec =
            r#"{"label":"Java: Run (Gradle)","command":"./gradlew","args":["run","-Pday=1"]}"#;
        let mut frame = KestrelString::EMPTY;
        let mut id4 = 0u64;
        assert_eq!(
            kestrel_task_runner_start_task(
                runner,
                cs(run_spec).as_ptr(),
                c"/aoc".as_ptr(),
                cs("src/main/java/Day01.java").as_ptr(),
                -1,
                4_000,
                &mut frame,
                &mut id4,
            ),
            KestrelStatus::Ok
        );
        let _ = take_bytes(&frame);
        runner_feed(
            runner,
            &Response::Output {
                id: id4,
                stream: kestrel_remote_proto::Stream::Stdout,
                data: "> Task :run\npart 1: 59\n\nBUILD SUCCESSFUL in 2s\n".into(),
            },
            4_100,
        );
        runner_feed(runner, &Response::Exit { id: id4, code: 0 }, 4_200);
        let output = runner_output(runner);
        assert!(
            output["stdout"].as_str().unwrap().contains("part 1: 59"),
            "{output:?}"
        );

        kestrel_task_runner_close(runner);
    }
}

// --------------------------------------------------------------- real Gradle

/// The full journey against a real Gradle binary: broken build →
/// located javac problem; Vim fix → located-by-line JUnit failure;
/// editor fix → green; `./gradlew run -Pday=1` prints the answer.
///
/// Ignored by default; run with:
/// `KESTREL_GRADLE_BIN=/path/to/gradle cargo test -p kestrel-capi --test aoc_capi_journey -- --ignored --nocapture`
#[test]
#[ignore = "needs KESTREL_GRADLE_BIN pointing at a real Gradle binary (and network for Maven Central on first run)"]
fn aoc_real_gradle_journey() {
    let Ok(gradle_bin) = std::env::var("KESTREL_GRADLE_BIN") else {
        panic!("KESTREL_GRADLE_BIN unset");
    };
    let root = fixture("realgradle");
    let root_str = root.to_string_lossy().into_owned();
    let gradlew = root.join("gradlew");
    std::fs::write(
        &gradlew,
        format!("#!/bin/sh\nexec {gradle_bin} --no-daemon \"$@\"\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (tx, rx) = sync_channel::<Response>(1024);
    let roots = std::sync::Arc::new(kestrel_remote::RootSet::new([root.clone()]).unwrap());
    let exec = kestrel_remote::ExecManager::with_roots(tx.clone(), roots);
    let runner = unsafe { kestrel_task_runner_new() };
    assert!(!runner.is_null());
    let mut now = 10_000u64;

    // One task end to end: capi start frame → daemon ExecManager →
    // real Gradle → frames back into the capi runner.
    let mut run_task = |label: &str, args_json: &str| {
        let spec = format!(r#"{{"label":"{label}","command":"./gradlew","args":{args_json}}}"#);
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        let st = unsafe {
            kestrel_task_runner_start_task(
                runner,
                cs(&spec).as_ptr(),
                cs(&root_str).as_ptr(),
                cs("src/main/java/Day01.java").as_ptr(),
                -1,
                now,
                &mut frame,
                &mut id,
            )
        };
        assert_eq!(st, KestrelStatus::Ok, "start {label}");
        let (req, _): (Request, usize) = decode(&unsafe { take_bytes(&frame) }).unwrap().unwrap();
        assert!(exec.handle(&req), "exec manager handles {label}");
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut finished = false;
        while Instant::now() < deadline && !finished {
            if let Ok(resp) = rx.recv_timeout(Duration::from_secs(5)) {
                now += 100;
                let effects = runner_feed(runner, &resp, now);
                if effects["outcome"] == "finished" {
                    finished = true;
                }
            }
        }
        assert!(finished, "{label} finished within deadline");
    };

    // 1. Broken build: located javac problem at Day01.java:21.
    run_task("Java: Test (Gradle) [broken]", r#"["test"]"#);
    let problems = runner_problems(runner);
    assert!(
        problems.as_array().unwrap().iter().any(|p| {
            p["file"]
                .as_str()
                .unwrap_or("")
                .ends_with("src/main/java/Day01.java")
                && p["line"] == 21
        }),
        "javac problems: {problems:?}"
    );
    assert_eq!(runner_summary(runner)["exit_code"], 1);

    // 2. Fix Day01 in Vim exactly like the shell loop, save to disk.
    unsafe {
        let vim = kestrel_vim_new(cs(DAY01_BROKEN).as_ptr());
        assert!(!vim.is_null());
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_vim_load_shipped_ideavimrc(vim, &mut out),
            KestrelStatus::Ok
        );
        let _ = take(&out);
        assert_eq!(
            kestrel_vim_set_filename(
                vim,
                cs(&format!("{root_str}/src/main/java/Day01.java")).as_ptr()
            ),
            KestrelStatus::Ok
        );
        let effects = vim_feed(vim, ":%s/totl/total/g<CR>/return total<CR>A;<Esc>:w<CR>");
        assert!(effects.contains("\"write\""), "{effects}");
        let fixed = vim_text(vim);
        assert_eq!(fixed, day01_fixed());
        std::fs::write(root.join("src/main/java/Day01.java"), &fixed).unwrap();
        assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
    }

    // 3. Now the JUnit failure surfaces, located at Day01Test.java:8.
    run_task("Java: Test (Gradle) [junit fail]", r#"["test"]"#);
    let problems = runner_problems(runner);
    assert!(
        problems
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["file"] == "Day01Test.java" && p["line"] == 8),
        "junit problems: {problems:?}"
    );
    assert_eq!(runner_summary(runner)["exit_code"], 1);

    // 4. Fix the expectation in the editor; the build goes green.
    unsafe {
        let test_text = std::fs::read_to_string(root.join("src/test/java/Day01Test.java")).unwrap();
        let ed = kestrel_editor_open(cs(&test_text).as_ptr());
        assert!(!ed.is_null());
        let at = test_text.find("assertEquals(41").unwrap() + "assertEquals(".len();
        assert_eq!(
            kestrel_editor_set_selection_utf16(ed, at, at + 2),
            KestrelStatus::Ok
        );
        assert_eq!(
            kestrel_editor_insert_text(ed, c"42".as_ptr()),
            KestrelStatus::Ok
        );
        let mut out = KestrelString::EMPTY;
        assert_eq!(kestrel_editor_text(ed, &mut out), KestrelStatus::Ok);
        let fixed = take(&out);
        std::fs::write(root.join("src/test/java/Day01Test.java"), &fixed).unwrap();
        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }
    run_task("Java: Test (Gradle) [green]", r#"["test"]"#);
    assert_eq!(runner_summary(runner)["exit_code"], 0);
    assert_eq!(runner_problems(runner).as_array().unwrap().len(), 0);

    // 5. Run Day 1: the answer is on stdout.
    run_task("Java: Run (Gradle) -Pday=1", r#"["run","-Pday=1"]"#);
    assert_eq!(runner_summary(runner)["exit_code"], 0);
    let output = runner_output(runner);
    assert!(
        output["stdout"].as_str().unwrap().contains("part 1: 59"),
        "{output:?}"
    );

    unsafe { kestrel_task_runner_close(runner) };
    let _ = std::fs::remove_dir_all(&root);
}
