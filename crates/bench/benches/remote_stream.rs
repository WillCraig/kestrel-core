use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_remote::exec::LossyUtf8Decoder;
use kestrel_remote_proto::{encode, Response, Stream};

/// The daemon's streaming hot path under a verbose build log: decode 1 MiB
/// of child output presented in 8 KiB pipe reads (with multibyte characters
/// straddling chunk boundaries) and encode one `Output` frame per chunk.
/// This is the per-chunk work between a child writing and the client
/// reading; it must stay far inside the frame budget.
fn stream_benches(c: &mut Criterion) {
    let mut data = Vec::with_capacity(1024 * 1024);
    while data.len() < 1024 * 1024 {
        data.extend_from_slice("   Compiling kestrel-core v0.1.0 — héllo €\n".as_bytes());
    }
    c.bench_function("remote/stream_output_1mib", |b| {
        b.iter(|| {
            let mut decoder = LossyUtf8Decoder::new();
            let mut total = 0usize;
            for chunk in data.chunks(8192) {
                let text = decoder.push(black_box(chunk));
                let frame = encode(&Response::Output {
                    id: 1,
                    stream: Stream::Stdout,
                    data: text,
                });
                total += frame.len();
            }
            total += decoder.finish().len();
            black_box(total)
        })
    });
}

criterion_group!(benches, stream_benches);
criterion_main!(benches);
