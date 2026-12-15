//! Search: fuzzy matching for the file finder and project-wide text search.

/// Project-wide text search: literal/regex search over a worktree with
/// streaming results, cancellation, and a replace-preview model.
pub mod project;

/// Scores "candidate" against "query" as a case-insensitive subsequence.
/// Returns None when it doesn't match. Higher is better.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    let mut score = 0u32;
    let mut prev_match: Option<usize> = None;
    let cand: Vec<char> = candidate.chars().collect();
    let mut ci = 0;
    for q in query.chars() {
        let q = q.to_ascii_lowercase();
        loop {
            let c = *cand.get(ci)?;
            if c.to_ascii_lowercase() == q {
                score += 1;
                if prev_match.is_some_and(|p| p + 1 == ci) {
                    score += 4;
                }
                if ci == 0 || matches!(cand[ci - 1], '/' | '_' | '-' | '.' | ' ') {
                    score += 3;
                }
                prev_match = Some(ci);
                ci += 1;
                break;
            }
            ci += 1;
        }
    }
    Some(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsequence_matching_and_ranking() {
        assert!(fuzzy_score("mrs", "src/main.rs").is_some());
        assert!(fuzzy_score("xyz", "src/main.rs").is_none());
        let tight = fuzzy_score("main", "src/main.rs").unwrap();
        let loose = fuzzy_score("main", "src/my_app/init.rs").unwrap();
        assert!(tight > loose);
    }
}
