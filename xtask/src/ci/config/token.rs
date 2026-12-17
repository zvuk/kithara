/// True when `value` is a non-empty ASCII token of letters, digits, `-`, `_`, or `.`.
#[must_use]
pub(crate) fn is_simple_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::is_simple_token;

    #[test]
    fn is_simple_token_accepts_account_safe_names() {
        assert!(is_simple_token("kithara-ci"));
        assert!(is_simple_token("owner.name_1"));
        assert!(!is_simple_token(""));
        assert!(!is_simple_token("../root"));
        assert!(!is_simple_token("ci user"));
    }
}
