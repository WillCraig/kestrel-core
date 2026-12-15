use std::path::PathBuf;
use std::process::Command;

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_git::Repository;
use kestrel_search::fuzzy_score;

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

/// Build a repository with 10,000 tracked files (100 dirs x 100 files)
/// and one commit, using the `git` CLI as a fixture builder. The product
/// code under test is gix-only; the CLI is used here purely to construct
/// a realistic on-disk repository, exactly like the integration tests.
fn build_10k_repo() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kestrel-bench-status-10k-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("bench fixture requires the git CLI");
        assert!(status.success(), "git {args:?} failed in bench setup");
    };

    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "kestrel-bench@example.com"]);
    git(&["config", "user.name", "Kestrel Bench"]);
    git(&["config", "commit.gpgsign", "false"]);
    for i in 0..10_000 {
        let sub = dir.join(format!("dir_{}", i / 100));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(format!("file_{i}.txt")), format!("content {i}\n")).unwrap();
    }
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "bench seed"]);
    dir
}

fn git_benches(c: &mut Criterion) {
    let dir = build_10k_repo();
    let repo = Repository::open(&dir).expect("open 10k-file bench repo");
    c.bench_function("git/status_10k_files", |b| {
        b.iter(|| black_box(repo.status().unwrap().len()));
    });
}

criterion_group!(benches, buffer_benches, search_benches, git_benches);
criterion_main!(benches);
