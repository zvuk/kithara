#![cfg(unix)]

use std::{
    env,
    ffi::OsString,
    fs,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

fn bin_exe_xtask() -> OsString {
    env::var_os("CARGO_BIN_EXE_xtask")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_xtask").into())
}

fn bin_exe_fake_tool() -> OsString {
    env::var_os("CARGO_BIN_EXE_fake-tool")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_fake-tool").into())
}

fn copy_executable(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination.parent().context("executable directory")?)?;
    let status = Command::new("cp").arg(source).arg(destination).status()?;
    ensure!(status.success(), "copy executable: {status}");
    Ok(())
}

fn scripted_double(path: &Path, script: &str) -> Result<()> {
    copy_executable(Path::new(&bin_exe_fake_tool()), path)?;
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
printf 'cache %s\n' "$*" >> "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/events"
if [ "$1" = alias ]; then exit 0; fi
printf '%s\n' listing >> "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/listings"
# Restore lists first; the source publisher lists next and reuses this layer.
if [ "$(wc -l < "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/listings")" -eq 2 ]; then
    if [ "$KITHARA_SOURCE_PUBLICATION_CLIENT" = failing ]; then
        printf '%s\n' publication-failed >> "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/events"
    else
        printf '%s\n' publication-complete >> "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/events"
    fi
fi
if [ "$KITHARA_SOURCE_PUBLICATION_CLIENT" = failing ]; then exit 19; fi
printf '%s\n' '{"items":[{"key":"existing.tar"}]}'
"#,
        )?;
        rc
    };
    let validator = root.join("bin/validate");
    scripted_double(
        &validator,
        r#"set -eu
printf '%s\n' validation-start >> "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/events"
printf '%s\n' VALIDATION_STARTED
if [ "$KITHARA_SOURCE_PUBLICATION_VALIDATION" = failing ]; then
    printf '%s\n' validation-failed >> "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/events"
    exit 23
fi
printf '%s\n' validation-passed >> "$KITHARA_SOURCE_PUBLICATION_TEST_ROOT/events"
"#,
    )?;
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
program = {validator}
role = "gate"
timeout_minutes = 1
publishes_sources = true
[[ext.ci.lanes.source-publication.steps]]
label = "validate after source publication"
args = []
"#,
            rc = toml::Value::String(rc.to_str().context("UTF-8 client path")?.to_owned()),
            validator = toml::Value::String(
                validator
                    .to_str()
                    .context("UTF-8 validator path")?
                    .to_owned()
            ),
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
    validation_fails: bool,
) -> Result<()> {
    let directory = fixture(trust, client)?;
    let root = directory.path();
    let mut command = Command::new(executable);
    command
        .args(["ci", "lane", "source-publication", "--kind", kind])
        .current_dir(root)
        .env("KITHARA_SOURCE_PUBLICATION_TEST_ROOT", root)
        .env("KITHARA_SOURCE_PUBLICATION_CLIENT", client)
        .env(
            "KITHARA_SOURCE_PUBLICATION_VALIDATION",
            if validation_fails {
                "failing"
            } else {
                "passing"
            },
        )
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
        event != "publish failed" && !validation_fails,
        "{diagnosis}"
    );
    let events = fs::read_to_string(root.join("events")).context("ordered lane events")?;
    let events: Vec<&str> = events.lines().collect();
    let validation = events.iter().position(|event| *event == "validation-start");
    if event == "publish failed" {
        assert!(validation.is_none(), "{diagnosis}\n{events:?}");
        assert_eq!(events.last(), Some(&"publication-failed"), "{diagnosis}");
    } else {
        let validation = validation.context("validation must run after publication admission")?;
        if event == "published" {
            assert_eq!(
                events[validation - 1],
                "publication-complete",
                "{diagnosis}"
            );
        } else {
            assert!(
                !events.iter().any(|event| event.starts_with("publication-")),
                "{diagnosis}"
            );
        }
        assert_eq!(
            events[validation + 1..],
            [if validation_fails {
                "validation-failed"
            } else {
                "validation-passed"
            }]
        );
    }
    let listings = events
        .iter()
        .filter(|event| event.starts_with("cache --json object list "))
        .count();
    let expected_listings = if client == "missing" {
        0
    } else if matches!(event, "published" | "publish failed") {
        2
    } else {
        1
    };
    assert_eq!(listings, expected_listings, "{diagnosis}\n{events:?}");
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
            Path::new(&bin_exe_xtask()),
            kind,
            trust,
            client,
            event,
            false,
        )?;
    }
    Ok(())
}

#[test]
fn a_renamed_cli_publishes_sources_without_a_sibling_xtask() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let executable = directory.path().join("kithara-ci");
    copy_executable(Path::new(&bin_exe_xtask()), &executable)?;
    assert!(!directory.path().join("xtask").exists());
    check_publication(
        &executable,
        "main",
        Some("review"),
        "available",
        "published",
        false,
    )
}

#[test]
fn source_publication_completes_before_failing_validation() -> Result<()> {
    check_publication(
        Path::new(&bin_exe_xtask()),
        "main",
        Some("review"),
        "available",
        "published",
        true,
    )
}
