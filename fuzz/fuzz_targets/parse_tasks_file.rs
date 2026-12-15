#![no_main]

use kestrel_tasks::spec::{parse_tasks_file, substitute, TaskContext};
use libfuzzer_sys::fuzz_target;
use std::collections::HashMap;

/// Tasks files come from disk — potentially from a cloned, untrusted
/// repository — so the parser and expander must never panic on arbitrary
/// bytes. The same no-panic property is covered for stable CI by the
/// proptest cases in `crates/tasks/src/spec.rs`.
fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Ok(file) = parse_tasks_file(&text) {
        let ctx = TaskContext::new("/ws")
            .with_file("src/main.rs")
            .with_line(7);
        for task in &file.tasks {
            let _ = task.expand(&ctx);
        }
        let _ = file.to_json();
    }
    let vars = HashMap::from([("FILE", "src/main.rs"), ("ROOT", "/ws"), ("LINE", "7")]);
    let _ = substitute(&text, &vars);
});
