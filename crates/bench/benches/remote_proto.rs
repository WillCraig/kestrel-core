//! Criterion benches for the remote wire protocol hot paths: frame
//! encode/decode. Every frame on every session crosses `decode`, so these
//! guard the per-message cost of exec output, PTY/LSP piping and search
//! streaming. Budgets live in `crates/bench/budgets.toml`.

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_remote_proto::{
    decode, encode, Capabilities, EnvEntry, ErrorCode, Request, Response, Stream,
};

fn sample_exec() -> Request {
    Request::Exec {
        id: 7,
        program: "cargo".into(),
        args: vec!["build".into(), "--release".into()],
        cwd: Some("/work/app".into()),
        env: vec![EnvEntry {
            key: "CARGO_TERM_COLOR".into(),
            value: "never".into(),
        }],
        stdin: None,
        timeout_ms: None,
    }
}

fn sample_hello() -> Request {
    Request::Hello {
        id: 1,
        protocol: 1,
        version: "0.1.0".into(),
        capabilities: Capabilities::all(),
        auth_token: None,
    }
}

fn wire_benches(c: &mut Criterion) {
    let exec = sample_exec();
    let exec_frame = encode(&exec);
    c.bench_function("remote-proto/encode_exec", |b| {
        b.iter(|| encode(black_box(&exec)))
    });
    c.bench_function("remote-proto/decode_exec", |b| {
        b.iter(|| decode::<Request>(black_box(&exec_frame)))
    });

    let hello_frame = encode(&sample_hello());
    c.bench_function("remote-proto/decode_hello", |b| {
        b.iter(|| decode::<Request>(black_box(&hello_frame)))
    });

    // A realistic streamed batch: 100 output chunks walked frame by frame.
    let mut stream = Vec::new();
    for i in 0..100 {
        stream.extend_from_slice(&encode(&Response::Output {
            id: 7,
            stream: if i % 2 == 0 {
                Stream::Stdout
            } else {
                Stream::Stderr
            },
            data: format!("line {i}: some compiler output text here\n"),
        }));
    }
    c.bench_function("remote-proto/decode_stream_100_frames", |b| {
        b.iter(|| {
            let mut rest: &[u8] = black_box(&stream);
            let mut count = 0usize;
            while let Ok(Some((_, used))) = decode::<Response>(rest) {
                count += 1;
                rest = &rest[used..];
            }
            count
        })
    });

    let err = Response::Error {
        id: 3,
        code: ErrorCode::Io,
        message: "failed to write output".into(),
    };
    c.bench_function("remote-proto/encode_error", |b| {
        b.iter(|| encode(black_box(&err)))
    });
}

criterion_group!(benches, wire_benches);
criterion_main!(benches);
