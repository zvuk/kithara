use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// Package directory of the crate whose test binary is running.
///
/// # Panics
/// Panics when `CARGO_MANIFEST_DIR` is unset.
#[must_use]
pub fn package() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
}

/// Arguments of `command`, in order, lossily converted to UTF-8 strings.
#[must_use]
pub fn args_of(command: &Command) -> Vec<String> {
    command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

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

/// Initialize a git repository at `root`, stage `paths`, commit, and return `HEAD`.
///
/// # Panics
/// Panics if spawning or running `git`, or decoding its `HEAD` output as UTF-8, fails.
#[must_use]
pub fn init_git_repo(root: &Path, paths: &[&str]) -> String {
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Tester"],
        {
            let mut args = vec!["add"];
            args.extend(paths.iter().copied());
            args
        },
        vec!["commit", "-q", "-m", "initial"],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(&args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }
    String::from_utf8(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .expect("git rev-parse")
            .stdout,
    )
    .expect("utf8 head")
    .trim()
    .to_owned()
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
