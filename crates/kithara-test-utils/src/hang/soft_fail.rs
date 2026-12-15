/// Whether a panic message is one a `soft_fail(...)` test tolerates: any
/// pattern found case-insensitively, with `timeout` also accepting the
/// `timed out` wording of the test timeout panics.
#[doc(hidden)]
#[must_use]
pub fn soft_fail_matches(patterns: &[&str], message: &str) -> bool {
    let message = message.to_lowercase();
    patterns.iter().any(|pattern| {
        let pattern = pattern.to_lowercase();
        message.contains(&pattern) || (pattern == "timeout" && message.contains("timed out"))
    })
}

#[cfg(test)]
mod tests {
    use super::soft_fail_matches;

    #[test]
    fn patterns_match_case_insensitively_and_timeout_matches_timed_out() {
        assert!(soft_fail_matches(&["Expected"], "an EXPECTED panic"));
        assert!(soft_fail_matches(
            &["boom", "timeout"],
            "test `t` timed out after 1s"
        ));
        assert!(!soft_fail_matches(&["expected"], "boom"));
        assert!(!soft_fail_matches(&["timed"], "timeout"));
        assert!(!soft_fail_matches(&[], "expected"));
    }
}
