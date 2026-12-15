//! Tasks: run/build task definitions, variable substitution, local or remote execution.

pub mod run_config;

pub use run_config::{
    compiled_output_path, day_number, from_task_spec, input_candidates, project_plan,
    resolve_input, run_plan, single_file_plan, InputMode, RunConfig, RunContext, RunPlan,
    DEFAULT_TIMEOUT_MS,
};

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    pub label: String,
    pub command: String,
    pub args: Vec<String>,
}

/// Replaces "$NAME" tokens (uppercase ASCII and _) with values from "vars".
/// Unknown tokens are left as-is.
pub fn substitute(template: &str, vars: &HashMap<&str, &str>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let n = after
            .find(|c: char| !(c.is_ascii_uppercase() || c == '_'))
            .unwrap_or(after.len());
        match vars.get(&after[..n]) {
            Some(v) if n > 0 => out.push_str(v),
            _ => {
                out.push('$');
                out.push_str(&after[..n]);
            }
        }
        rest = &after[n..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_known_vars() {
        let vars = HashMap::from([("FILE", "src/main.rs"), ("ROOT", "/w")]);
        assert_eq!(
            substitute("rustc $FILE -o $ROOT/out", &vars),
            "rustc src/main.rs -o /w/out"
        );
        assert_eq!(substitute("echo $NOPE $", &vars), "echo $NOPE $");
    }
}
