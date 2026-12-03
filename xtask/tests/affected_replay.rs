#![cfg(unix)]

use std::{fs, process::Command};

#[test]
fn independent_replay_resolves_rust_module_paths() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("affected_replay_sources.py"),
        include_str!("fixtures/affected_replay_sources.py"),
    )?;
    let tests = directory.path().join("test_affected_replay_sources.py");
    fs::write(
        &tests,
        include_str!("fixtures/test_affected_replay_sources.py"),
    )?;
    let output = Command::new("python3").arg("-B").arg(tests).output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}
