use std::{collections::BTreeSet, fs, path::Path};

use kithara_test_utils::kithara;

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

fn parse_bin_names(manifest: &str) -> BTreeSet<String> {
    let mut bins = BTreeSet::new();
    let mut in_bin = false;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_bin = trimmed == "[[bin]]";
            continue;
        }
        if !in_bin {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("name")
            && let Some(rhs) = rest.trim_start().strip_prefix('=')
        {
            let value = rhs.trim().trim_matches('"');
            if !value.is_empty() {
                bins.insert(value.to_owned());
            }
        }
    }
    bins
}

#[doc = include_str!("../README.md")]
#[kithara::test(native, flash(false))]
fn fuzz_readme_targets_exist_in_manifest() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let readme = include_str!("../README.md");
    let manifest_text = fs::read_to_string(&manifest_path).expect("read fuzz manifest");
    let bins = parse_bin_names(&manifest_text);
    assert!(!bins.is_empty(), "fuzz manifest defines [[bin]] targets");

    let concrete_targets: Vec<&str> = fenced_shell_lines(readme)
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
