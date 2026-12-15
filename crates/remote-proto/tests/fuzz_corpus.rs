//! Regression corpus: every seed in `fuzz/corpus/` must decode without
//! panicking (the same files seed the cargo-fuzz targets). When fuzzing
//! finds a crash, its input lands here as a regression test.

use kestrel_remote_proto::{decode, Request, Response};
use std::path::PathBuf;

fn corpus_files(target: &str) -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus")
        .join(target);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    files
}

fn check_no_panic(data: &[u8]) {
    if let Ok(Some((_, used))) = decode::<Request>(data) {
        assert!(used >= 4 && used <= data.len());
    }
    if let Ok(Some((_, used))) = decode::<Response>(data) {
        assert!(used >= 4 && used <= data.len());
    }
    // Walk concatenated frames the way a streaming reader would.
    let mut rest = data;
    while let Ok(Some((_, used))) = decode::<Request>(rest) {
        assert!(used >= 4 && used <= rest.len());
        rest = &rest[used..];
    }
}

#[test]
fn seed_corpus_decodes_without_panicking() {
    let mut checked = 0usize;
    for target in ["decode_request", "decode_response"] {
        for file in corpus_files(target) {
            let data = std::fs::read(&file).unwrap();
            check_no_panic(&data);
            checked += 1;
        }
    }
    assert!(
        checked >= 4,
        "seed corpus missing ({checked} files checked)"
    );
}
