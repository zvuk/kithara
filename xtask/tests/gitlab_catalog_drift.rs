#![cfg(feature = "cli")]

use std::{env, process::Command};

#[test]
fn committed_rules_match_the_catalog() {
    let binary = env::var_os("CARGO_BIN_EXE_xtask")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_xtask").into());
    let status = Command::new(binary)
        .args(["ci", "gitlab", "--check"])
        .status()
        .expect("run the GitLab catalog check");
    assert!(status.success(), "GitLab catalog check failed: {status}");
}
