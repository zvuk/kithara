//! Contract checks for workspace packages whose README usage examples are
//! CLI invocations rather than Rust library snippets.

use std::{collections::BTreeSet, fs, path::PathBuf};

fn workspace_root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root")
        .to_path_buf()
}

fn fenced_shell_lines(markdown: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut in_shell = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if in_shell {
                in_shell = false;
            } else {
                let lang = rest.split([',', ' ']).next().unwrap_or("");
                in_shell = matches!(lang, "sh" | "bash" | "shell");
            }
            continue;
        }
        if in_shell {
            lines.push(line.trim());
        }
    }
    lines
}

#[doc = include_str!("../../crates/kithara-workspace-hack/README.md")]
#[test]
fn workspace_hack_readme_commands_match_hakari_recipe() {
    let root = workspace_root();
    let readme = fs::read_to_string(root.join("crates/kithara-workspace-hack/README.md"))
        .expect("read kithara-workspace-hack README");
    let deps_just =
        fs::read_to_string(root.join(".config/just/deps.just")).expect("read deps.just");

    let hakari_subcommands: Vec<&str> = fenced_shell_lines(&readme)
        .into_iter()
        .filter_map(|line| line.strip_prefix("cargo hakari "))
        .map(|rest| rest.split_whitespace().next().unwrap_or(""))
        .filter(|sub| !sub.is_empty())
        .collect();

    assert!(
        !hakari_subcommands.is_empty(),
        "kithara-workspace-hack README must document cargo hakari usage commands"
    );
    for subcommand in hakari_subcommands {
        assert!(
            deps_just.contains(&format!("cargo hakari {subcommand}")),
            "README documents `cargo hakari {subcommand}`, which is missing from .config/just/deps.just"
        );
    }
    assert!(
        root.join(".config/hakari.toml").is_file(),
        "kithara-workspace-hack README references .config/hakari.toml"
    );
}

#[doc = include_str!("../../tests/fuzz/README.md")]
#[test]
fn fuzz_readme_targets_exist_in_manifest() {
    let root = workspace_root();
    let readme =
        fs::read_to_string(root.join("tests/fuzz/README.md")).expect("read kithara-fuzz README");
    let manifest_text =
        fs::read_to_string(root.join("tests/fuzz/Cargo.toml")).expect("read fuzz manifest");
    let manifest: toml::Value = toml::from_str(&manifest_text).expect("valid fuzz Cargo.toml");

    let bins: BTreeSet<&str> = manifest
        .get("bin")
        .and_then(toml::Value::as_array)
        .expect("fuzz manifest defines [[bin]] targets")
        .iter()
        .filter_map(|entry| entry.get("name").and_then(toml::Value::as_str))
        .collect();

    let concrete_targets: Vec<&str> = fenced_shell_lines(&readme)
        .into_iter()
        .filter_map(|line| line.strip_prefix("cargo +nightly fuzz run "))
        .filter_map(|rest| rest.split_whitespace().next())
        .filter(|target| !target.starts_with('<'))
        .collect();

    assert!(
        !concrete_targets.is_empty(),
        "tests/fuzz/README.md must document at least one concrete fuzz target invocation"
    );
    for target in concrete_targets {
        assert!(
            bins.contains(target),
            "tests/fuzz/README.md documents fuzz target `{target}`, which is missing from tests/fuzz/Cargo.toml ({bins:?})"
        );
    }
}
