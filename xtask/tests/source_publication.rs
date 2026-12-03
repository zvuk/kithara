#![cfg(unix)]

use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

fn copy_executable(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination.parent().context("executable directory")?)?;
    let status = Command::new("cp").arg(source).arg(destination).status()?;
    ensure!(status.success(), "copy executable: {status}");
    Ok(())
}

fn scripted_double(path: &Path, script: &str) -> Result<()> {
    copy_executable(Path::new(env!("CARGO_BIN_EXE_fake-tool")), path)?;
    let mut script_path = path.as_os_str().to_os_string();
    script_path.push(".sh");
    fs::write(script_path, script)?;
    Ok(())
}

fn fixture(trust: Option<&str>, client: &str) -> Result<TempDir> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir(root.join(".config"))?;
    fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(root.join("Cargo.lock"), "version = 4\n")?;
    let pins = include_str!("../../.config/ci-pins.toml");
    fs::write(root.join(".config/ci-pins.toml"), pins)?;
    let pins: toml::Value = toml::from_str(pins)?;
    let version = pins["cargo_tools"]["cargo-nextest"]
        .as_str()
        .context("nextest version pin")?;
    let nextest = root
        .join("cargo/kithara-nextest")
        .join(trust.unwrap_or("quarantine"))
        .join(format!("{}-{}", env::consts::OS, env::consts::ARCH))
        .join(version)
        .join("bin/cargo-nextest");
    scripted_double(
        &nextest,
        &format!("printf '%s\\n' 'cargo-nextest {version}'\n"),
    )?;
    let rc = if client == "missing" {
        root.join("missing/rc")
    } else {
        let rc = root.join("bin/rc");
        scripted_double(
            &rc,
            r#"set -eu
printf '%s\n' "$*" >> "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/rc-calls"
if [ "$1" = alias ]; then exit 0; fi
if [ "$KITHARA_SOURCE_PUBLICATION_CLIENT" = failing ]; then exit 19; fi
printf '%s\n' '{"items":[{"key":"existing.tar"}]}'
"#,
        )?;
        rc
    };
    fs::write(
        root.join(".config/xtask.toml"),
        format!(
            r#"
[tools.rc]
program = {rc}
[ext.ci]
pins = ".config/ci-pins.toml"
[ext.ci.lanes.source-publication]
cache_group = "host"
label = "source-publication"
os = "{os}"
program = "rm"
role = "gate"
timeout_minutes = 1
publishes_sources = true
[[ext.ci.lanes.source-publication.steps]]
label = "clear restore calls"
args = ["-f", "rc-calls"]
"#,
            rc = toml::Value::String(rc.to_str().context("UTF-8 client path")?.to_owned()),
            os = env::consts::OS,
        ),
    )?;
    Ok(directory)
}

fn check_publication(
    executable: &Path,
    kind: &str,
    trust: Option<&str>,
    client: &str,
    event: &str,
) -> Result<()> {
    let directory = fixture(trust, client)?;
    let root = directory.path();
    let mut command = Command::new(executable);
    command
        .args(["ci", "lane", "source-publication", "--kind", kind])
        .current_dir(root)
        .env("KITHARA_SOURCE_PUBLICATION_TEST_ROOT", root)
        .env("KITHARA_SOURCE_PUBLICATION_CLIENT", client)
        .env("CARGO_HOME", root.join("cargo"))
        .env("SCCACHE_BUCKET", "kithara-test-shared")
        .env("SCCACHE_ENDPOINT", "http://cache.invalid:9000")
        .env("AWS_ACCESS_KEY_ID", "test-key")
        .env("AWS_SECRET_ACCESS_KEY", "test-secret")
        .env_remove("CI")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .stdin(Stdio::null());
    if let Some(trust) = trust {
        command.env("KITHARA_CACHE_TRUST", trust);
    } else {
        command.env_remove("KITHARA_CACHE_TRUST");
    }
    let output = command.output().context("run source publication lane")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let context = format!("kind={kind} trust={}", trust.unwrap_or("quarantine"));
    let diagnosis = format!(
        "{context} client={client}: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.status.success(),
        event != "publish failed",
        "{diagnosis}"
    );
    assert_eq!(
        root.join("rc-calls").exists(),
        matches!(event, "published" | "publish failed"),
        "{diagnosis}"
    );
    let expected = format!("dependency sources {event} {context}");
    let publication = stdout
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| line.starts_with(&expected))
        .with_context(|| diagnosis.clone())?;
    if matches!(event, "skipped" | "unavailable") {
        assert!(publication.contains("; reason="), "{diagnosis}");
    }
    Ok(())
}

#[test]
fn source_publication_obeys_resolved_trust_and_reports_outcomes() -> Result<()> {
    for (kind, trust, client, event) in [
        ("main", None, "available", "skipped"),
        ("main", Some("quarantine"), "available", "skipped"),
        ("main", Some("review"), "available", "published"),
        ("main", Some("trusted"), "available", "published"),
        ("branch", Some("review"), "available", "skipped"),
        ("merge-request", Some("trusted"), "available", "skipped"),
        ("main", Some("review"), "missing", "unavailable"),
        ("main", Some("trusted"), "failing", "publish failed"),
    ] {
        check_publication(
            Path::new(env!("CARGO_BIN_EXE_xtask")),
            kind,
            trust,
            client,
            event,
        )?;
    }
    Ok(())
}

#[test]
fn a_renamed_cli_publishes_sources_without_a_sibling_xtask() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let executable = directory.path().join("kithara-ci");
    copy_executable(Path::new(env!("CARGO_BIN_EXE_xtask")), &executable)?;
    assert!(!directory.path().join("xtask").exists());
    check_publication(
        &executable,
        "main",
        Some("review"),
        "available",
        "published",
    )
}
