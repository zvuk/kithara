use std::{fs, path::PathBuf};

use kithara_test_utils::kithara;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|crates| crates.parent())
        .expect("kithara-workspace-hack lives under crates/")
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

#[doc = include_str!("../README.md")]
#[kithara::test(native, flash(false))]
fn workspace_hack_readme_commands_match_hakari_recipe() {
    let root = workspace_root();
    let readme = include_str!("../README.md");
    let deps_just =
        fs::read_to_string(root.join(".config/just/deps.just")).expect("read deps.just");

    let hakari_subcommands: Vec<&str> = fenced_shell_lines(readme)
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
