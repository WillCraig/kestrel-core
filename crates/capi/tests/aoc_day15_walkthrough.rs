//! AoC Day 15 *new-day* walkthrough through the C API, the way Will
//! will use it live on Dec 15: duplicate yesterday's file as a
//! template, create today's `src/main/java/Day15.java` +
//! `inputs/day15.txt`, edit in Vim mode, run via the Gradle stub,
//! parse the javac problem, jump to it, fix, re-run green, and read
//! a ~1 MiB input through the remote fs frames.
//!
//! The Day 1 journey (#362) and the Day 15 dress rehearsal (#448)
//! cover opening an *existing* broken file; this covers the steps
//! they do not: template creation over the remote frames, the
//! editor-embedded Vim `:e`/`:w` shapes for a brand-new file, the
//! shell-side jump-to-problem computation (there is no line/col
//! export — see the walkthrough issues), and a 1 MiB input read /
//! write over `kestrel_remote_fs_*` frames (the rehearsal read its
//! input from the local fixture disk, not over the wire).

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::Duration;

use kestrel_capi::editor::*;
use kestrel_capi::remote::*;
use kestrel_capi::tasks::*;
use kestrel_capi::vim::*;
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use kestrel_remote::DaemonFs;
use kestrel_remote_proto::{decode, encode, Request, Response};

const DAY14: &str = r#"import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;

public final class Day14 {
    public static void main(String[] args) throws IOException {
        Path input = args.length > 0 ? Path.of(args[0]) : Path.of("inputs/day14.txt");
        String data = Files.readString(input);
        System.out.println("part 1: " + solve(data));
    }

    static long solve(String data) {
        long total = 0;
        for (String token : data.trim().split("\\s+")) {
            total += Long.parseLong(token);
        }
        return total;
    }
}
"#;

/// Stub gradlew: fails while the TODO15 marker is in Day15.java,
/// pointing at the `solve` stub line; green + answer once fixed.
const STUB_GRADLEW: &str = r#"#!/bin/sh
if grep -q "TODO15" src/main/java/Day15.java; then
    line=$(grep -n "TODO15" src/main/java/Day15.java | head -n 1 | cut -d: -f1)
    echo "> Task :compileJava FAILED"
    echo "$PWD/src/main/java/Day15.java:$line: error: ';' expected"
    echo "        return totl // TODO15"
    echo "                   ^"
    echo "1 error"
    echo "BUILD FAILED in 1s"
    exit 1
fi
echo "> Task :run"
echo "part 1: 69280"
echo "BUILD SUCCESSFUL in 1s"
exit 0
"#;

struct Fixture {
    root: PathBuf,
    root_str: String,
    day14_abs: String,
    day15_abs: String,
    input15_abs: String,
}

fn fixture() -> Fixture {
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "kestrel-aoc-walk15-{}-{}",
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
    write(
        "build.gradle",
        "plugins { id 'application' }\n\ngroup = 'aoc'\n\napplication {\n    mainClass = 'Day15'\n}\n",
    );
    let day14 = write("src/main/java/Day14.java", DAY14);
    write("inputs/day14.txt", "1\n2\n3\n");
    let gradlew = write("gradlew", STUB_GRADLEW);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let root_str = root.to_string_lossy().into_owned();
    Fixture {
        day15_abs: format!("{root_str}/src/main/java/Day15.java"),
        input15_abs: format!("{root_str}/inputs/day15.txt"),
        day14_abs: day14.to_string_lossy().into_owned(),
        root,
        root_str,
    }
}

// ------------------------------------------------------------ FFI helpers

unsafe fn cs(s: &str) -> CString {
    CString::new(s).unwrap()
}

unsafe fn take(out: &KestrelString) -> String {
    if out.len == 0 || out.ptr.is_null() {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) };
    let s = String::from_utf8_lossy(bytes).into_owned();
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

// ---------------------------------------------------------- remote shuttle

struct Shuttle {
    ws: *mut KestrelRemoteWorkspace,
    daemon: DaemonFs,
    #[allow(dead_code)]
    tx: std::sync::mpsc::SyncSender<Response>,
    rx: Receiver<Response>,
}

impl Shuttle {
    fn new(root: &Path) -> Self {
        let (tx, rx) = sync_channel::<Response>(1024);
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

    fn roundtrip(&self, frame: Vec<u8>) -> Vec<serde_json::Value> {
        let (req, _): (Request, usize) = decode(&frame).unwrap().unwrap();
        assert!(self.daemon.handle(&req, &self.tx), "daemon handles {req:?}");
        let mut events = Vec::new();
        loop {
            match self.rx.recv_timeout(Duration::from_secs(10)) {
                Ok(resp) => {
                    let terminal = resp.is_terminal();
                    events.extend(self.feed_resp(&resp));
                    if terminal {
                        break;
                    }
                }
                Err(e) => panic!("roundtrip timeout: {e}"),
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
                    c"walk15".as_ptr(),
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

    fn fs_read(&self, path: &str, offset: i64, max: i64) -> Vec<serde_json::Value> {
        unsafe {
            let mut frame = KestrelString::EMPTY;
            kestrel_remote_fs_read(
                self.ws,
                cs(path).as_ptr(),
                offset,
                max,
                &mut frame,
                std::ptr::null_mut(),
            );
            self.roundtrip(take_bytes(&frame))
        }
    }

    fn fs_write(&self, path: &str, data: &str) -> Vec<serde_json::Value> {
        unsafe {
            let mut frame = KestrelString::EMPTY;
            kestrel_remote_fs_write(
                self.ws,
                cs(path).as_ptr(),
                cs(data).as_ptr(),
                1,
                &mut frame,
                std::ptr::null_mut(),
            );
            self.roundtrip(take_bytes(&frame))
        }
    }

    fn fs_stat(&self, path: &str) -> Vec<serde_json::Value> {
        unsafe {
            let mut frame = KestrelString::EMPTY;
            kestrel_remote_fs_stat(self.ws, cs(path).as_ptr(), &mut frame, std::ptr::null_mut());
            self.roundtrip(take_bytes(&frame))
        }
    }
}

impl Drop for Shuttle {
    fn drop(&mut self) {
        unsafe { kestrel_remote_workspace_close(self.ws) };
    }
}

// ------------------------------------------------------------- editor/vim

unsafe fn ed_text(ed: *mut KestrelEditor) -> String {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_editor_text(ed, &mut out) },
        KestrelStatus::Ok
    );
    unsafe { take(&out) }
}

unsafe fn ed_save_bytes(ed: *mut KestrelEditor) -> Vec<u8> {
    let mut out = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_editor_save_bytes(ed, &mut out) },
        KestrelStatus::Ok
    );
    unsafe { take_bytes(&out) }
}

unsafe fn ed_vim_feed(ed: *mut KestrelEditor, notation: &str) -> String {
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

unsafe fn ed_head_utf16(ed: *mut KestrelEditor) -> usize {
    let (mut anchor, mut head) = (0usize, 0usize);
    assert_eq!(
        unsafe { kestrel_editor_selection_utf16(ed, &mut anchor, &mut head) },
        KestrelStatus::Ok
    );
    head
}

/// Drains the editor event queue, returning the `Diagnostic`
/// events as (0-based line, UTF-16 column, path).
unsafe fn ed_drain_diagnostics(ed: *mut KestrelEditor) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    loop {
        let mut ev: KestrelEvent = unsafe { std::mem::zeroed() };
        match unsafe { kestrel_editor_next_event(ed, &mut ev) } {
            KestrelStatus::Ok => {
                let path = if ev.path.len == 0 || ev.path.ptr.is_null() {
                    String::new()
                } else {
                    let bytes = unsafe {
                        std::slice::from_raw_parts(ev.path.ptr.cast::<u8>(), ev.path.len)
                    };
                    String::from_utf8_lossy(bytes).into_owned()
                };
                if ev.kind == KestrelEventKind::Diagnostic {
                    out.push((ev.line, ev.column_utf16, path));
                }
                assert_eq!(
                    unsafe { kestrel_string_free(&ev.message) },
                    KestrelStatus::Ok
                );
                assert_eq!(unsafe { kestrel_string_free(&ev.path) }, KestrelStatus::Ok);
            }
            KestrelStatus::NoEvent => break,
            other => panic!("next_event {other:?}"),
        }
    }
    out
}

/// The shell-side jump-to-problem computation Will's shell must do
/// today: fetch the whole text, split lines, count chars then map
/// the 1-based char column to a UTF-16 offset by hand.
fn shell_offset_for_problem(text: &str, line1: usize, col1_char: usize) -> usize {
    let line_start_char = text
        .split_inclusive('\n')
        .take(line1 - 1)
        .map(|l| l.chars().count())
        .sum::<usize>();
    let line = text.split('\n').nth(line1 - 1).unwrap_or("");
    let upto: String = line.chars().take(col1_char.saturating_sub(1)).collect();
    text.chars()
        .take(line_start_char)
        .map(|c| c.len_utf16())
        .sum::<usize>()
        + upto.chars().map(|c| c.len_utf16()).sum::<usize>()
}

// ------------------------------------------------------------------- tests

#[test]
fn walkthrough_new_day_from_template_run_fix_rerun() {
    let fx = fixture();
    let sh = Shuttle::new(&fx.root);
    sh.hello();

    // --- create Day15.java from the Day14 template over the wire ---
    let ev = sh.fs_read(&fx.day14_abs, -1, -1);
    assert_eq!(ev[0]["kind"], "fs_read");
    let day14 = ev[0]["data"].as_str().unwrap().to_string();
    assert_eq!(day14, DAY14);

    let mut template = day14.replace("Day14", "Day15").replace("day14", "day15");
    template = template.replace("return total;", "return totl; // TODO15");
    let ev = sh.fs_write(&fx.day15_abs, &template);
    assert!(
        ev.iter().any(|e| e["kind"] == "ack"),
        "create Day15.java: {ev:?}"
    );
    assert!(Path::new(&fx.day15_abs).exists());

    // --- create today's input (the paste Will does from the browser) ---
    let ev = sh.fs_write(&fx.input15_abs, "69280\n");
    assert!(
        ev.iter().any(|e| e["kind"] == "ack"),
        "create day15.txt: {ev:?}"
    );
    let ev = sh.fs_stat(&fx.day15_abs);
    eprintln!("[walk15] stat Day15.java: {ev:?}");

    // --- open the new file in the editor, Vim mode on ---
    unsafe {
        let ed = kestrel_editor_open_bytes(template.as_ptr(), template.len());
        assert!(!ed.is_null());
        assert_eq!(
            kestrel_editor_set_language(ed, cs(&fx.day15_abs).as_ptr()),
            KestrelStatus::Ok
        );
        assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
        let mut out = KestrelString::EMPTY;
        let st = kestrel_editor_vim_load_shipped_ideavimrc(ed, &mut out);
        eprintln!(
            "[walk15] editor shipped ideavimrc: st={st:?} diags={}",
            take(&out)
        );
        assert_eq!(
            kestrel_editor_vim_set_filename(ed, cs(&fx.day15_abs).as_ptr()),
            KestrelStatus::Ok
        );

        // `:w` on a brand-new file: what does the write effect carry?
        ed_vim_feed(ed, "ggO// Advent of Code day 15<Esc>");
        let effects = ed_vim_feed(ed, ":w<CR>");
        eprintln!("[walk15] :w effects (new file): {effects}");
        assert!(effects.contains("\"write\""), "{effects}");

        let saved = ed_save_bytes(ed);
        let ev = sh.fs_write(&fx.day15_abs, std::str::from_utf8(&saved).unwrap());
        assert!(ev.iter().any(|e| e["kind"] == "ack"), "save Day15: {ev:?}");

        // --- run via the stub gradlew executed by the real daemon ---
        let (tx, rx) = sync_channel::<Response>(1024);
        #[allow(unused_variables)]
        let exec = {
            let roots =
                std::sync::Arc::new(kestrel_remote::RootSet::new([fx.root.clone()]).unwrap());
            kestrel_remote::ExecManager::with_roots(tx, roots)
        };
        let runner = kestrel_task_runner_new();
        assert!(!runner.is_null());
        let mut now = 50_000u64;
        let mut run_once = |first: bool| {
            let mut frame = KestrelString::EMPTY;
            let mut id = 0u64;
            let st = if first {
                // Build the run plan through the core (#513): the
                // Gradle project plan derives -Pday=15 from the file
                // name; existence comes from the paths the shell
                // already listed (known_paths), input mode None
                // because the Java code reads inputs/day15.txt
                // itself.
                let mut plan_out = KestrelString::EMPTY;
                assert_eq!(
                    kestrel_tasks_run_plan_json(
                        cs(&fx.root_str).as_ptr(),
                        cs("src/main/java/Day15.java").as_ptr(),
                        -1,
                        2,
                        std::ptr::null(),
                        cs(r#"["gradlew","build.gradle"]"#).as_ptr(),
                        &mut plan_out,
                    ),
                    KestrelStatus::Ok
                );
                let plan_json = take(&plan_out);
                let plan: serde_json::Value = serde_json::from_str(&plan_json).unwrap();
                assert_eq!(plan["run"]["program"], "./gradlew", "{plan_json}");
                assert_eq!(plan["run"]["args"], serde_json::json!(["run", "-Pday=15"]));
                assert_eq!(plan["compile"], serde_json::Value::Null);
                kestrel_task_runner_start_plan(
                    runner,
                    cs(&plan_json).as_ptr(),
                    std::ptr::null(),
                    now,
                    &mut frame,
                    &mut id,
                )
            } else {
                kestrel_task_runner_rerun_last(runner, now, &mut frame, &mut id)
            };
            assert_eq!(st, KestrelStatus::Ok, "start task");
            let (req, _): (Request, usize) = decode(&take_bytes(&frame)).unwrap().unwrap();
            assert!(exec.handle(&req), "exec handles {req:?}");
            loop {
                let resp = rx.recv_timeout(Duration::from_secs(10)).unwrap();
                now += 100;
                let enc = encode(&resp);
                let mut fout = KestrelString::EMPTY;
                let mut eff = KestrelString::EMPTY;
                assert_eq!(
                    kestrel_task_runner_feed_frame(
                        runner,
                        enc.as_ptr(),
                        enc.len(),
                        now,
                        &mut fout,
                        &mut eff
                    ),
                    KestrelStatus::Ok
                );
                let _ = take_bytes(&fout);
                let effects: serde_json::Value = serde_json::from_str(&take(&eff)).unwrap();
                if effects["outcome"] == "finished" {
                    break;
                }
            }
        };

        run_once(true);
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_task_runner_problems(runner, &mut out),
            KestrelStatus::Ok
        );
        let problems_json = take(&out);
        let problems: serde_json::Value = serde_json::from_str(&problems_json).unwrap();
        eprintln!("[walk15] problems: {problems}");
        let p = &problems[0];
        assert_eq!(p["severity"], "error");
        let line = p["line"].as_u64().unwrap() as usize;
        let col = p["col"].as_u64().unwrap_or(1) as usize;

        // --- the same problems as editor Diagnostic events (#514) ---
        assert_eq!(
            kestrel_editor_push_problems_json(
                ed,
                cs(&problems_json).as_ptr(),
                cs(&fx.root_str).as_ptr()
            ),
            KestrelStatus::Ok
        );
        let diagnostics = ed_drain_diagnostics(ed);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].0, line - 1, "0-based line");
        assert_eq!(
            diagnostics[0].1,
            col - 1,
            "ASCII line: UTF-16 col = char col - 1"
        );
        assert!(
            diagnostics[0].2.ends_with("src/main/java/Day15.java"),
            "root-relative path: {}",
            diagnostics[0].2
        );

        // --- jump to the error via the line/col export (#512) ---
        // Cross-checked against the manual shell-side computation
        // this replaces (whole-text fetch + char→UTF-16 math).
        let text = ed_text(ed);
        let offset = shell_offset_for_problem(&text, line, col);
        let mut via_export = usize::MAX;
        assert_eq!(
            kestrel_editor_offset_utf16_for_line_col(ed, line as i32, col as i32, &mut via_export),
            KestrelStatus::Ok
        );
        assert_eq!(
            via_export, offset,
            "export matches manual shell computation"
        );
        assert_eq!(
            kestrel_editor_set_selection_line_col(ed, line as i32, col as i32),
            KestrelStatus::Ok
        );
        assert_eq!(ed_head_utf16(ed), offset);

        // --- fix in Vim, save, rerun green, read the answer ---
        ed_vim_feed(ed, ":%s/totl/total/<CR>");
        ed_vim_feed(ed, ":%s/TODO15/done/<CR>");
        let effects = ed_vim_feed(ed, ":w<CR>");
        assert!(effects.contains("\"write\""), "{effects}");
        let saved = ed_save_bytes(ed);
        let ev = sh.fs_write(&fx.day15_abs, std::str::from_utf8(&saved).unwrap());
        assert!(ev.iter().any(|e| e["kind"] == "ack"), "save fix: {ev:?}");

        run_once(false);
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_task_runner_last_summary(runner, &mut out),
            KestrelStatus::Ok
        );
        let summary: serde_json::Value = serde_json::from_str(&take(&out)).unwrap();
        assert_eq!(summary["succeeded"], true, "{summary:?}");
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_task_runner_output_text(runner, &mut out),
            KestrelStatus::Ok
        );
        let output: serde_json::Value = serde_json::from_str(&take(&out)).unwrap();
        assert!(
            output["stdout"].as_str().unwrap().contains("part 1: 69280"),
            "{output:?}"
        );

        kestrel_task_runner_close(runner);
        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }
    let _ = std::fs::remove_dir_all(&fx.root);
}

#[test]
fn walkthrough_large_input_over_remote_frames() {
    let fx = fixture();
    let sh = Shuttle::new(&fx.root);
    sh.hello();

    // ~1 MiB of input, as Will would paste/fetch it.
    let mut input = String::with_capacity(1 << 20);
    let mut i: u64 = 0;
    while input.len() < (1 << 20) {
        input.push_str(&format!(
            "{} {} {}\n",
            i.wrapping_mul(2654435761) % 100000,
            i % 97,
            i
        ));
        i += 1;
    }
    input.push_str("DAY15TAILNEEDLE\n");

    // fs_write of the whole 1 MiB through the frame builder (C string).
    let ev = sh.fs_write(&fx.input15_abs, &input);
    assert!(
        ev.iter().any(|e| e["kind"] == "ack"),
        "write 1MiB: {:?}",
        ev.iter().map(|e| e["kind"].clone()).collect::<Vec<_>>()
    );
    assert_eq!(std::fs::read(&fx.input15_abs).unwrap().len(), input.len());

    // fs_read whole file back over the frames.
    let ev = sh.fs_read(&fx.input15_abs, -1, -1);
    assert_eq!(ev[0]["kind"], "fs_read");
    assert_eq!(ev[0]["data"].as_str().unwrap().len(), input.len());
    assert!(ev[0]["data"]
        .as_str()
        .unwrap()
        .ends_with("DAY15TAILNEEDLE\n"));

    // Chunked tail read.
    let tail_off = (input.len() - 20) as i64;
    let ev = sh.fs_read(&fx.input15_abs, tail_off, 20);
    eprintln!("[walk15] chunked tail read: {ev:?}");
    assert_eq!(ev[0]["data"].as_str().unwrap().len(), 20);

    let _ = std::fs::remove_dir_all(&fx.root);
}

/// The template-export creation path (#682): ask the core for
/// today's paths + skeleton, write both files, open/edit in Vim,
/// and run the Gradle plan to green — the Day-1 shape the
/// copy-yesterday walkthrough above cannot cover.
#[test]
fn walkthrough_create_day_from_template_export() {
    let fx = fixture();
    let sh = Shuttle::new(&fx.root);
    sh.hello();

    unsafe {
        // --- ask the core for today ---
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_tasks_aoc_day_json(cs(&fx.root_str).as_ptr(), 15, &mut out),
            KestrelStatus::Ok
        );
        let day: serde_json::Value = serde_json::from_str(&take(&out)).unwrap();
        assert_eq!(day["day"], 15);
        let source_path = day["source_path"].as_str().unwrap().to_string();
        let input_path = day["input_path"].as_str().unwrap().to_string();
        let template = day["template"].as_str().unwrap().to_string();
        assert_eq!(source_path, fx.day15_abs);
        assert_eq!(input_path, fx.input15_abs);
        assert!(
            template.contains("public final class Day15 {"),
            "{template}"
        );

        // --- create both files over the wire ---
        let ev = sh.fs_write(&source_path, &template);
        assert!(
            ev.iter().any(|e| e["kind"] == "ack"),
            "create Day15: {ev:?}"
        );
        let ev = sh.fs_write(&input_path, "5 5\n");
        assert!(
            ev.iter().any(|e| e["kind"] == "ack"),
            "create input: {ev:?}"
        );

        // --- open in the editor, Vim on, first real edit ---
        let ed = kestrel_editor_open_bytes(template.as_ptr(), template.len());
        assert!(!ed.is_null());
        assert_eq!(
            kestrel_editor_set_language(ed, cs(&source_path).as_ptr()),
            KestrelStatus::Ok
        );
        assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
        let mut rc_out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_editor_vim_load_shipped_ideavimrc(ed, &mut rc_out),
            KestrelStatus::Ok
        );
        let _ = take(&rc_out);
        assert_eq!(
            kestrel_editor_vim_set_filename(ed, cs(&source_path).as_ptr()),
            KestrelStatus::Ok
        );
        // Both stubs return the input length ("5 5\n" = 4) so the run
        // below proves the edited template, not the skeleton, ran.
        ed_vim_feed(ed, ":%s/return 0;/return data.length();/<CR>");
        let effects = ed_vim_feed(ed, ":w<CR>");
        assert!(effects.contains("\"write\""), "{effects}");
        let saved = ed_save_bytes(ed);
        let ev = sh.fs_write(&source_path, std::str::from_utf8(&saved).unwrap());
        assert!(ev.iter().any(|e| e["kind"] == "ack"), "save edit: {ev:?}");

        // --- Cmd-R: Gradle plan for the template file, fed the
        // stub daemon's green frames by hand ---
        let mut plan_out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_tasks_run_plan_json(
                cs(&fx.root_str).as_ptr(),
                cs("src/main/java/Day15.java").as_ptr(),
                -1,
                2,
                std::ptr::null(),
                cs(r#"["gradlew","build.gradle"]"#).as_ptr(),
                &mut plan_out,
            ),
            KestrelStatus::Ok
        );
        let plan_json = take(&plan_out);
        let plan: serde_json::Value = serde_json::from_str(&plan_json).unwrap();
        assert_eq!(plan["run"]["program"], "./gradlew", "{plan_json}");
        assert_eq!(plan["run"]["args"], serde_json::json!(["run", "-Pday=15"]));

        let runner = kestrel_task_runner_new();
        assert!(!runner.is_null());
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        assert_eq!(
            kestrel_task_runner_start_plan(
                runner,
                cs(&plan_json).as_ptr(),
                std::ptr::null(),
                60_000,
                &mut frame,
                &mut id,
            ),
            KestrelStatus::Ok
        );
        let (req, _): (Request, usize) = decode(&take_bytes(&frame)).unwrap().unwrap();
        let frames = [
            Response::Output {
                id: req.id(),
                stream: kestrel_remote_proto::Stream::Stdout,
                data: "part 1: 4\npart 2: 4\n".into(),
            },
            Response::Exit {
                id: req.id(),
                code: 0,
            },
        ];
        for resp in &frames {
            let enc = encode(resp);
            let mut fout = KestrelString::EMPTY;
            let mut eff = KestrelString::EMPTY;
            assert_eq!(
                kestrel_task_runner_feed_frame(
                    runner,
                    enc.as_ptr(),
                    enc.len(),
                    60_100,
                    &mut fout,
                    &mut eff
                ),
                KestrelStatus::Ok
            );
            let _ = take_bytes(&fout);
            let _ = take(&eff);
        }
        let mut summary_out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_task_runner_last_summary(runner, &mut summary_out),
            KestrelStatus::Ok
        );
        let summary: serde_json::Value = serde_json::from_str(&take(&summary_out)).unwrap();
        assert_eq!(summary["succeeded"], true, "{summary:?}");
        let mut output_out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_task_runner_output_text(runner, &mut output_out),
            KestrelStatus::Ok
        );
        let output: serde_json::Value = serde_json::from_str(&take(&output_out)).unwrap();
        assert!(
            output["stdout"].as_str().unwrap().contains("part 1: 4"),
            "{output:?}"
        );

        kestrel_task_runner_close(runner);
        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }
    let _ = std::fs::remove_dir_all(&fx.root);
}

/// Exploratory probes for shapes the walkthrough above does not pin.
/// Findings are printed (run with --nocapture); soft asserts only
/// catch crashes/hangs.
#[test]
fn walkthrough_probes_e_newfile_unicode_and_empties() {
    // P1: `:e <path>` on the editor-embedded Vim bridge (the natural
    // "create today's file" gesture): does it clobber the buffer,
    // half-load, or surface a clean edit effect for the shell?
    unsafe {
        let ed = kestrel_editor_open(c"yesterday's day 14 code\n".as_ptr());
        assert!(!ed.is_null());
        assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
        let before = ed_text(ed);
        let effects = ed_vim_feed(ed, ":e /aoc/src/main/java/Day15.java<CR>");
        let after = ed_text(ed);
        eprintln!(
            "[walk15] editor :e effects={effects:?} text_changed={} after={after:?}",
            before != after
        );
        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }

    // P2: `:e` on the standalone Vim handle.
    unsafe {
        let vim = kestrel_vim_new(c"yesterday\n".as_ptr());
        assert!(!vim.is_null());
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_vim_feed(vim, cs(":e /aoc/Day15.java<CR>").as_ptr(), &mut out),
            KestrelStatus::Ok
        );
        let effects = take(&out);
        let mut out = KestrelString::EMPTY;
        assert_eq!(kestrel_vim_text(vim, &mut out), KestrelStatus::Ok);
        eprintln!(
            "[walk15] standalone :e effects={effects:?} text={:?}",
            take(&out)
        );
        assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
    }

    // P3: empty-document construction shapes for a new file.
    unsafe {
        let a = kestrel_editor_open(std::ptr::null());
        eprintln!("[walk15] editor_open(null) null={}", a.is_null());
        if !a.is_null() {
            assert_eq!(kestrel_editor_close(a), KestrelStatus::Ok);
        }
        let b = kestrel_editor_open_bytes(std::ptr::null(), 0);
        eprintln!("[walk15] editor_open_bytes(null,0) null={}", b.is_null());
        if !b.is_null() {
            assert_eq!(kestrel_editor_close(b), KestrelStatus::Ok);
        }
    }

    // P4: javac caret column vs UTF-16 offset on a unicode line.
    // Line 2 has an emoji (2 UTF-16 units, 1 char) before the typo;
    // the caret char column and the UTF-16 column diverge by one.
    unsafe {
        let text = "class Day15 {\n    String s = \"\u{1f600}\"; totl\n}\n";
        let javac = "/aoc/src/main/java/Day15.java:2: error: ';' expected\n    String s = \"\u{1f600}\"; totl\n                     ^\n1 error\n";
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_tasks_parse_problems(cs(javac).as_ptr(), &mut out),
            KestrelStatus::Ok
        );
        let problems: serde_json::Value = serde_json::from_str(&take(&out)).unwrap();
        eprintln!("[walk15] unicode javac problem: {problems}");
        let _ = text;
    }

    // P5: set_language("") on a .txt editor (empty designator?).
    unsafe {
        let ed = kestrel_editor_open_bytes(b"42\n".as_ptr(), 3);
        assert!(!ed.is_null());
        let st_empty = kestrel_editor_set_language(ed, c"".as_ptr());
        let st_none = kestrel_editor_set_language(ed, c"none".as_ptr());
        let st_text = kestrel_editor_set_language(ed, c"text".as_ptr());
        eprintln!("[walk15] set_language(\"\")={st_empty:?} (\"none\")={st_none:?} (\"text\")={st_text:?}");
        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }
}
