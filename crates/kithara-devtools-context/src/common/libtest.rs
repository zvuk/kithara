/// The libtest arguments that run one `#[ignore]`d test of this binary.
///
/// A test needing a real child spawns the test binary itself and names an
/// ignored test inside it. `module_path!()` expands at its call site, so it
/// arrives here as an argument rather than being read here.
#[must_use]
pub fn child_test_args(module: &str, name: &str) -> Vec<String> {
    let module = module.split_once("::").map_or(module, |(_, module)| module);
    vec![
        format!("{module}::{name}"),
        "--exact".to_owned(),
        "--ignored".to_owned(),
        "--nocapture".to_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use super::child_test_args;

    #[test]
    fn strips_crate_prefix_from_module_path() {
        assert_eq!(
            child_test_args("foo::bar::baz", "test_x"),
            vec![
                "bar::baz::test_x".to_owned(),
                "--exact".to_owned(),
                "--ignored".to_owned(),
                "--nocapture".to_owned(),
            ]
        );
    }

    #[test]
    fn keeps_bare_module_unchanged() {
        assert_eq!(
            child_test_args("bar", "test_x"),
            vec![
                "bar::test_x".to_owned(),
                "--exact".to_owned(),
                "--ignored".to_owned(),
                "--nocapture".to_owned(),
            ]
        );
    }
}
