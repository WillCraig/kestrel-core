//! Criterion benches for the kestrel-remote SSH client (issue #16).
//!
//! These cover the client's pure hot paths: frame decoding (every daemon
//! message), host detection / version parsing (once per connection),
//! shell quoting (per remote command), backoff computation (per reconnect)
//! and known_hosts lookup (per connection). Budgets for these live in
//! `crates/bench/budgets.toml`.

use std::sync::Arc;

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_remote::client::{
    shell_quote, AcceptNewHost, BackoffPolicy, FrameStream, HostInfo, HostKeyVerifier, Identity,
    KnownHostsVerifier,
};
use kestrel_remote_proto::{encode, Capabilities, Response};

fn pong_frame(version: &str) -> Vec<u8> {
    encode(&Response::Pong {
        id: 7,
        protocol: 0,
        version: version.to_string(),
        capabilities: Capabilities::default(),
    })
}

fn frame_benches(c: &mut Criterion) {
    let frame = pong_frame("0.2.0");
    c.bench_function("remote/frame_decode_response", |b| {
        b.iter_batched(
            || {
                let mut s = FrameStream::new();
                s.push(black_box(&frame));
                s
            },
            |mut s| black_box(s.next_message::<Response>().unwrap()),
            criterion::BatchSize::SmallInput,
        )
    });

    // Worst-case chunking: SSH delivers data in small packets.
    let chunked: Vec<Vec<u8>> = frame.chunks(7).map(<[u8]>::to_vec).collect();
    c.bench_function("remote/frame_decode_chunked", |b| {
        b.iter(|| {
            let mut s = FrameStream::new();
            for chunk in &chunked {
                s.push(black_box(chunk));
            }
            black_box(s.next_message::<Response>().unwrap())
        })
    });
}

fn host_benches(c: &mut Criterion) {
    c.bench_function("remote/parse_uname_sm", |b| {
        b.iter(|| black_box(HostInfo::parse_uname_sm(black_box("Darwin arm64\n")).unwrap()))
    });
    c.bench_function("remote/shell_quote_path", |b| {
        b.iter(|| {
            black_box(shell_quote(black_box(
                "/Users/testuser/.kestrel/bin/kestrel-remote",
            )))
        })
    });
}

fn backoff_benches(c: &mut Criterion) {
    let policy = BackoffPolicy::default();
    c.bench_function("remote/backoff_delay", |b| {
        b.iter(|| black_box(policy.delay(black_box(12), black_box(0.5))))
    });
}

fn known_hosts_benches(c: &mut Criterion) {
    // Build a 1,000-entry known_hosts file once; lookup reads it per call
    // (russh semantics), matching the per-connection cost.
    let dir =
        std::env::temp_dir().join(format!("kestrel-bench-known-hosts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("known_hosts");
    let learner = KnownHostsVerifier::with_callback(path.clone(), Arc::new(AcceptNewHost));
    let mut target_key = None;
    for i in 0..1000 {
        let identity = Identity::generate_ed25519().unwrap();
        let key = identity.public_key();
        let host = if i == 999 {
            target_key = Some(key.clone());
            "builder.local".to_string()
        } else {
            format!("host-{i}.local")
        };
        assert!(learner.verify(&host, 22, &key).unwrap());
    }
    let target_key = target_key.unwrap();

    let verifier = KnownHostsVerifier::strict(path.clone());
    // NOTE: the fixture directory is intentionally left in the OS temp dir;
    // criterion runs iterations after this setup function returns.
    c.bench_function("remote/known_hosts_lookup_1k", |b| {
        b.iter(|| {
            black_box(
                verifier
                    .verify(black_box("builder.local"), 22, black_box(&target_key))
                    .unwrap(),
            )
        })
    });
}

criterion_group!(
    remote_benches,
    frame_benches,
    host_benches,
    backoff_benches,
    known_hosts_benches
);
criterion_main!(remote_benches);
