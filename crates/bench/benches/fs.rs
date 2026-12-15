use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_project::fs::{block_on, FakeFs, Fs, LocalFs};
use kestrel_remote::DaemonFs;
use std::path::Path;

fn fakefs_benches(c: &mut Criterion) {
    let fs = FakeFs::new();
    let dir = Path::new("src");
    block_on(fs.create_dir_all(dir)).unwrap();
    let path = dir.join("main.rs");
    let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    block_on(fs.write_atomic(&path, &data)).unwrap();

    c.bench_function("fs/fakefs_write_read_4k", |b| {
        b.iter(|| {
            block_on(fs.write_atomic(black_box(&path), black_box(&data))).unwrap();
            black_box(block_on(fs.read(&path)).unwrap().len())
        })
    });

    let tree = FakeFs::new();
    let tree_dir = Path::new("d");
    block_on(tree.create_dir_all(tree_dir)).unwrap();
    for i in 0..1000 {
        let file = tree_dir.join(format!("file_{i:04}.txt"));
        block_on(tree.write_atomic(&file, b"x")).unwrap();
    }
    c.bench_function("fs/fakefs_read_dir_1000", |b| {
        b.iter(|| black_box(block_on(tree.read_dir(tree_dir)).unwrap().len()))
    });
}

fn localfs_benches(c: &mut Criterion) {
    // Unique scratch dir under the system tempdir, removed afterwards.
    let root = std::env::temp_dir().join(format!("kestrel-fs-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let fs = LocalFs::new(&root).unwrap();
    let path = Path::new("main.rs");
    let data: Vec<u8> = (0..65_536u32).map(|i| (i % 251) as u8).collect();
    block_on(fs.write_atomic(path, &data)).unwrap();

    c.bench_function("fs/localfs_write_atomic_64k", |b| {
        b.iter(|| {
            block_on(fs.write_atomic(black_box(path), black_box(&data))).unwrap();
        })
    });
    c.bench_function("fs/localfs_read_64k", |b| {
        b.iter(|| black_box(block_on(fs.read(path)).unwrap().len()))
    });

    let _ = std::fs::remove_dir_all(&root);
}

fn remote_resolve_benches(c: &mut Criterion) {
    // The daemon's per-request containment check (issue #49): every
    // Fs*/Search path pays it, so it must stay a few microseconds.
    let root = std::env::temp_dir().join(format!("kestrel-resolve-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"fn main() {}\n").unwrap();
    let fs = DaemonFs::new([&root]).unwrap();
    let raw = root.join("src/main.rs").to_string_lossy().into_owned();

    c.bench_function("remote/fs_resolve_1k", |b| {
        b.iter(|| {
            for _ in 0..1000 {
                black_box(fs.resolve(black_box(&raw)).unwrap());
            }
        })
    });

    let _ = std::fs::remove_dir_all(&root);
}

criterion_group!(
    benches,
    fakefs_benches,
    localfs_benches,
    remote_resolve_benches
);
criterion_main!(benches);
