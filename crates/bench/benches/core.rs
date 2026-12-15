use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_editor::undo::{Edit, RecordOptions, UndoConfig, UndoTree};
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

#[derive(Clone, Debug)]
enum BenchEdit {
    Insert { pos: usize },
    Delete { pos: usize },
}

impl Edit for BenchEdit {
    fn invert(&self) -> Self {
        match *self {
            BenchEdit::Insert { pos } => BenchEdit::Delete { pos },
            BenchEdit::Delete { pos } => BenchEdit::Insert { pos },
        }
    }
}

fn undo_tree_with_typing_burst(edits: usize) -> UndoTree<BenchEdit, usize> {
    let mut tree = UndoTree::new(0usize);
    for i in 0..edits {
        tree.record(
            BenchEdit::Insert { pos: i },
            i,
            i + 1,
            (i as u64) * 10,
            RecordOptions::typing(),
        )
        .unwrap();
    }
    tree.flush_pending();
    tree
}

fn undo_tree_chain(nodes: usize, config: UndoConfig) -> UndoTree<BenchEdit, usize> {
    let mut tree = UndoTree::with_config(0usize, config);
    for i in 0..nodes {
        tree.record(
            BenchEdit::Insert { pos: i },
            i,
            i + 1,
            (i as u64) * 1000,
            RecordOptions::standalone(),
        )
        .unwrap();
    }
    tree
}

fn undo_benches(c: &mut Criterion) {
    c.bench_function("editor/undo_record_typing_100", |b| {
        b.iter_batched(
            || UndoTree::<BenchEdit, usize>::new(0),
            |mut tree| {
                for i in 0..100usize {
                    tree.record(
                        BenchEdit::Insert { pos: i },
                        i,
                        i + 1,
                        (i as u64) * 10,
                        RecordOptions::typing(),
                    )
                    .unwrap();
                }
                tree.flush_pending();
                black_box(tree.current_node())
            },
            BatchSize::SmallInput,
        )
    });
    c.bench_function("editor/undo_record_standalone_100", |b| {
        b.iter_batched(
            || UndoTree::<BenchEdit, usize>::new(0),
            |mut tree| {
                for i in 0..100usize {
                    tree.record(
                        BenchEdit::Insert { pos: i },
                        i,
                        i + 1,
                        (i as u64) * 1000,
                        RecordOptions::standalone(),
                    )
                    .unwrap();
                }
                black_box(tree.current_node())
            },
            BatchSize::SmallInput,
        )
    });
    c.bench_function("editor/undo_undo_redo_burst_100", |b| {
        b.iter_batched(
            || undo_tree_with_typing_burst(100),
            |mut tree| {
                let undo = tree.undo().unwrap();
                black_box(undo.edits.len());
                let redo = tree.redo().unwrap();
                black_box(redo.edits.len())
            },
            BatchSize::SmallInput,
        )
    });
    c.bench_function("editor/undo_jump_to_root_100_nodes", |b| {
        b.iter_batched(
            || undo_tree_chain(100, UndoConfig::default()),
            |mut tree| {
                let step = tree.jump_to(0).unwrap();
                black_box(step.edits.len())
            },
            BatchSize::SmallInput,
        )
    });
    c.bench_function("editor/undo_record_with_pruning_200", |b| {
        b.iter_batched(
            || UndoTree::<BenchEdit, usize>::with_config(0, UndoConfig::new(64, 1024, 300)),
            |mut tree| {
                for i in 0..200usize {
                    tree.record(
                        BenchEdit::Insert { pos: i },
                        i,
                        i + 1,
                        (i as u64) * 1000,
                        RecordOptions::standalone(),
                    )
                    .unwrap();
                }
                black_box(tree.transaction_count())
            },
            BatchSize::SmallInput,
        )
    });
}

criterion_group!(benches, buffer_benches, search_benches, undo_benches);
criterion_main!(benches);
