/// Whether `token` matches a POSIX `NAME=VALUE` shell environment assignment.
#[must_use]
pub fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
        && !name.as_bytes()[0].is_ascii_digit()
}

#[cfg(test)]
mod tests {
    use super::is_env_assignment;

    #[test]
    fn accepts_posix_env_assignments() {
        assert!(is_env_assignment("FOO=1"));
        assert!(is_env_assignment("_BAR=x"));
    }

    #[test]
    fn rejects_non_assignments() {
        assert!(!is_env_assignment("1BAD=1"));
        assert!(!is_env_assignment("foo/bar=1"));
        assert!(!is_env_assignment("-F=1"));
        assert!(!is_env_assignment("=1"));
        assert!(!is_env_assignment("NO_EQUALS"));
    }
}
