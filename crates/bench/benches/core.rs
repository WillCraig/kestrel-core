use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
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

fn commands_benches(c: &mut Criterion) {
    use kestrel_commands::{Binding, Context, Dispatcher, KeySequence, Keymap, Keystroke};
    // A realistic keymap: 256 single-stroke bindings plus a chord.
    let mut keymap = Keymap::new();
    for i in 0..256 {
        keymap.bind(Binding::new(
            KeySequence::parse(&format!("cmd-f{i}")).unwrap(),
            format!("bench.cmd{i}"),
        ));
    }
    keymap.bind(Binding::new(
        KeySequence::parse("cmd-k cmd-s").unwrap(),
        "bench.chord",
    ));
    let ctx = Context::with("editor");
    let bound = Keystroke::parse("cmd-f42").unwrap();
    let first = Keystroke::parse("cmd-k").unwrap();
    let second = Keystroke::parse("cmd-s").unwrap();

    let mut dispatcher = Dispatcher::new(&keymap);
    c.bench_function("commands/dispatch_bound", |b| {
        b.iter(|| {
            let out = dispatcher.dispatch(black_box(&bound), black_box(&ctx));
            black_box(out);
        })
    });

    let mut second_turn = false;
    c.bench_function("commands/dispatch_chord", |b| {
        b.iter(|| {
            let stroke = if second_turn {
                black_box(&second)
            } else {
                black_box(&first)
            };
            second_turn = !second_turn;
            let out = dispatcher.dispatch(stroke, black_box(&ctx));
            black_box(out);
        })
    });

    c.bench_function("commands/parse_sequence", |b| {
        b.iter(|| black_box(KeySequence::parse(black_box("cmd-k cmd-s"))))
    });
}

criterion_group!(benches, buffer_benches, search_benches, commands_benches);
criterion_main!(benches);
