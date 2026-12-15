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

/// The `soft_fail(...)` verdict for a panic that reached test `test`. The
/// harness timeout panic quotes the test name, so the name is masked first: a
/// pattern found only there would tolerate every timeout of that test.
#[doc(hidden)]
#[must_use]
pub fn soft_fail_tolerates(test: &str, patterns: &[&str], message: &str) -> bool {
    soft_fail_matches(patterns, &message.replace(&format!("`{test}`"), "``"))
}

#[cfg(test)]
mod tests {
    use super::{soft_fail_matches, soft_fail_tolerates};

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

    #[test]
    fn the_test_name_in_a_timeout_panic_is_not_a_tolerated_failure() {
        let timeout = "test `unexpected_panic_fails` timed out after 1s";
        assert!(!soft_fail_tolerates(
            "unexpected_panic_fails",
            &["expected"],
            timeout
        ));
        assert!(soft_fail_tolerates(
            "unexpected_panic_fails",
            &["timeout"],
            timeout
        ));
        assert!(soft_fail_tolerates(
            "unexpected_panic_fails",
            &["expected"],
            "an expected panic"
        ));
    }
}
