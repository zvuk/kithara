use std::{path::Path, process::Command};

#[test]
fn no_default_feature_graph_excludes_syntax_and_architecture() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "tree",
            "--locked",
            "--offline",
            "-p",
            "kithara-devtools",
            "--no-default-features",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .output()
        .expect("minimal dependency tree");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout).expect("UTF-8 dependency tree");
    assert!(
        tree.lines()
            .any(|line| line.starts_with("kithara-devtools v")),
        "{tree}"
    );
    for forbidden in ["syn v", "kithara-devtools-arch v"] {
        assert!(
            !tree.lines().any(|line| line.starts_with(forbidden)),
            "{tree}"
        );
    }
}

#[cfg(all(feature = "commands", feature = "lint", feature = "viz"))]
#[test]
fn default_features_keep_the_complete_command_surface() {
    use clap::Subcommand as _;

    let command =
        kithara_devtools::CoreCommand::augment_subcommands(clap::Command::new("devtools"));
    let mut names: Vec<_> = command
        .get_subcommands()
        .map(clap::Command::get_name)
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "ast-grep",
            "audit",
            "audit-clippy",
            "check",
            "ci-report",
            "clippy",
            "format",
            "health",
            "init",
            "lint",
            "manifest",
            "orphans",
            "perf",
            "perf-compare",
            "powerset",
            "quality",
            "scope",
            "semver",
            "similarity",
            "stress",
            "test",
            "test-census",
            "typos",
            "viz"
        ]
    );
}
