use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use kestrel_tasks::defaults::detect_kinds;
use kestrel_tasks::spec::{parse_tasks_file, TaskContext, TaskGroup, TaskSpec, TasksFile};
use std::path::PathBuf;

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

fn tasks_benches(c: &mut Criterion) {
    // A hand-grown project tasks file: 50 tasks carrying $FILE/$ROOT/$LINE
    // variables, like a real .kestrel/tasks.json.
    let groups = [TaskGroup::Build, TaskGroup::Run, TaskGroup::Test];
    let tasks: Vec<TaskSpec> = (0..50)
        .map(|i| {
            let mut t = TaskSpec::new(format!("Task {i}"), "cargo");
            t.args = vec![
                "build".to_string(),
                "--file=$FILE".to_string(),
                "${ROOT}/out:$LINE".to_string(),
            ];
            t.cwd = Some("$ROOT".to_string());
            t.env.insert("TARGET".to_string(), "$FILE".to_string());
            t.group = Some(groups[i % groups.len()]);
            t
        })
        .collect();
    let file = TasksFile::new(tasks);
    let json = file.to_json();
    let ctx = TaskContext::new("/workspaces/demo")
        .with_file("src/main.rs")
        .with_line(128);

    c.bench_function("tasks/parse_50_tasks", |b| {
        b.iter(|| parse_tasks_file(black_box(&json)))
    });
    c.bench_function("tasks/expand_50_tasks", |b| {
        b.iter(|| {
            file.tasks.iter().for_each(|t| {
                black_box(t.expand(&ctx));
            });
        })
    });

    // Detection over a large directory listing, markers buried at the end.
    let mut paths: Vec<PathBuf> = (0..10_000)
        .map(|i| PathBuf::from(format!("src/module_{i}/file_{i}.rs")))
        .collect();
    paths.push(PathBuf::from("Cargo.toml"));
    paths.push(PathBuf::from("package.json"));
    c.bench_function("tasks/detect_10k_paths", |b| {
        b.iter(|| black_box(detect_kinds(paths.iter().map(PathBuf::as_path))))
    });
}

criterion_group!(benches, buffer_benches, search_benches, tasks_benches);
criterion_main!(benches);
