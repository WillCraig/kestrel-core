//! Fuzz target for task variable substitution (`kestrel-tasks`).
//!
//! Task templates come from `.kestrel/tasks.json` (project config —
//! checked-in, possibly hostile when a repo is cloned). Substitution
//! must be total: with no variables it is the identity (unknown tokens
//! pass through verbatim), and templates without `$` always pass
//! through untouched.
//!
//! Run: `cargo fuzz run task_substitute` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_tasks::substitute;
use libfuzzer_sys::fuzz_target;
use std::collections::HashMap;

fuzz_target!(|data: &[u8]| {
    let template: String = String::from_utf8_lossy(data).chars().take(1024).collect();

    assert_eq!(
        substitute(&template, &HashMap::new()),
        template,
        "empty vars: identity"
    );
    if !template.contains('$') {
        let vars: HashMap<&str, &str> = HashMap::from([("FILE", "x"), ("ROOT", "y")]);
        assert_eq!(substitute(&template, &vars), template, "no $: untouched");
    }

    // Derived variable map: keys are template $-tokens when present.
    let mut vars: HashMap<&str, &str> = HashMap::new();
    for name in ["FILE", "ROOT", "A", "OUT_DIR", ""] {
        if template.contains(&format!("${name}")) {
            vars.insert(name, "VALUE");
        }
    }
    let once = substitute(&template, &vars);
    // Substitution terminates and its output re-substitutes without
    // panicking; known tokens are gone unless a value reintroduces one
    // (our values contain no '$', so exactly: no known token survives).
    let twice = substitute(&once, &vars);
    assert_eq!(twice, once, "substitution is idempotent for $-free values");
    let _ = substitute(&twice, &HashMap::new());
});
