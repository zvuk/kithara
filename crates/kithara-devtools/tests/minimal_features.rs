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
