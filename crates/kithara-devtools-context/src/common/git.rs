/// True when `value` is a 40-character lowercase or uppercase hex Git object name.
#[must_use]
pub fn is_valid_git_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::is_valid_git_sha;

    #[test]
    fn is_valid_git_sha_accepts_forty_hex_digits() {
        assert!(is_valid_git_sha(&"a".repeat(40)));
        assert!(!is_valid_git_sha(&"a".repeat(39)));
        assert!(!is_valid_git_sha(&format!("{}g", "a".repeat(39))));
    }
}
