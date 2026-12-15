use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_project::fs::{block_on, FakeFs, Fs, LocalFs};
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

criterion_group!(benches, fakefs_benches, localfs_benches);
criterion_main!(benches);
