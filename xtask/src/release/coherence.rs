use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::{notes, tag};
use crate::{ci::process::Process, config::ReleaseConfig};

#[derive(Deserialize)]
struct NpmPackage {
    name: String,
    version: String,
}

pub(super) fn verify(process: &Process, cfg: &ReleaseConfig, version: &str) -> Result<()> {
    check_manifests(cfg, version, |file| {
        fs::read_to_string(process.root().join(file)).with_context(|| format!("reading {file}"))
    })?;
    let wrapper = if cfg!(windows) {
        "android/gradlew.bat"
    } else {
        "android/gradlew"
    };
    let mut gradle = process.command_in(process.root().join(wrapper), "android");
    gradle.args(["--quiet", "--console=plain", ":sdkPublicationVersions"]);
    let output = process.capture_command(&mut gradle, "read Android publication versions")?;
    check_android(&output, version)
}

pub(super) fn check_manifests<F>(cfg: &ReleaseConfig, version: &str, read: F) -> Result<String>
where
    F: Fn(&str) -> Result<String>,
{
    tag::validate_version(version)?;
    let manifest: toml::Value =
        toml::from_str(&read("Cargo.toml")?).context("parsing Cargo.toml")?;
    let workspace = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("package"))
        .and_then(|package| package.get("version"))
        .and_then(toml::Value::as_str)
        .context("Cargo.toml lacks a workspace package version")?;
    check_version("Cargo.toml", workspace, version)?;

    let swift = read(&cfg.manifest)?;
    let (swift_version, _) = tag::manifest_stamp(&swift)?;
    check_version(&cfg.manifest, swift_version, version)?;

    let npm: NpmPackage =
        serde_json::from_str(&read("web/package.json")?).context("parsing web/package.json")?;
    ensure!(
        npm.name == "@kithara/player",
        "expected @kithara/player in web/package.json"
    );
    check_version("web/package.json", &npm.version, version)?;
    check_changelog(&read(&cfg.changelog.output)?, version)?;
    Ok(swift)
}

pub(super) fn check_archives(
    process: &Process,
    unzip: &str,
    artifacts: &Path,
    version: &str,
) -> Result<()> {
    check_coordinates(version, |artifact| {
        let archive = artifacts.join(format!("{artifact}.aar"));
        let mut command = process.command(unzip);
        command
            .arg("-p")
            .arg(&archive)
            .arg("META-INF/kithara/coordinate");
        process.capture_command(&mut command, &format!("read {artifact}.aar metadata"))
    })
}

fn check_version(channel: &str, found: &str, expected: &str) -> Result<()> {
    ensure!(
        found == expected,
        "{channel} has version {found}, expected {expected}"
    );
    Ok(())
}

fn check_android(output: &str, version: &str) -> Result<()> {
    check_coordinates(version, |artifact| {
        let prefix = format!("com.kithara:{artifact}:");
        let mut coordinates = output.lines().filter(|line| line.starts_with(&prefix));
        let found = coordinates
            .next()
            .with_context(|| format!("missing Android publication {artifact}"))?;
        ensure!(
            coordinates.next().is_none(),
            "duplicate Android publication {artifact}"
        );
        Ok(found.to_owned())
    })
}

fn check_coordinates<F>(version: &str, read: F) -> Result<()>
where
    F: Fn(&str) -> Result<String>,
{
    for artifact in ["kithara", "kithara-okhttp"] {
        let found = read(artifact)?;
        let expected = format!("com.kithara:{artifact}:{version}");
        ensure!(
            found == expected,
            "Android publication {artifact} has coordinate {found:?}, expected {expected}"
        );
    }
    Ok(())
}

pub(super) fn check_changelog(text: &str, version: &str) -> Result<()> {
    let (release, _) = text
        .lines()
        .filter_map(|line| line.strip_prefix("## "))
        .find(|heading| !heading.starts_with("[Unreleased]"))
        .and_then(|heading| heading.strip_prefix('[')?.split_once(']'))
        .context("CHANGELOG.md lacks a release heading")?;
    check_version("CHANGELOG.md", release, version)?;
    ensure!(
        !notes::changelog_section(text, version)?.is_empty(),
        "CHANGELOG.md lacks notes for {version}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ci::process::Recording, config::ChangelogConfig};

    fn check(changed: &str, npm: Option<&str>) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let version = |channel: &str| if channel == changed { "1.1.0" } else { "1.0.0" };
        fs::create_dir(root.join("web"))?;
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[workspace.package]\nversion = \"{}\"\n",
                version("Cargo.toml")
            ),
        )?;
        let package = serde_json::json!({
            "name": "@kithara/player", "version": version("web/package.json")
        })
        .to_string();
        fs::write(root.join("web/package.json"), npm.unwrap_or(&package))?;
        fs::write(
            root.join("Package.swift"),
            format!(
                "let version = \"{}\"\nlet checksum = \"{}\"\n",
                version("Package.swift"),
                "ab".repeat(32)
            ),
        )?;
        fs::write(
            root.join("CHANGELOG.md"),
            format!(
                "## [Unreleased]\n\n## [{}]\n- Release\n\n## [0.9.0]\n- Older\n",
                version("CHANGELOG.md")
            ),
        )?;
        let properties = format!(
            "com.kithara:kithara:{}\ncom.kithara:kithara-okhttp:{}",
            version("kithara"),
            version("kithara-okhttp")
        );
        let process = Process::recording(root, Recording::default().with_reply(&[], &properties));
        let cfg = ReleaseConfig {
            manifest: "Package.swift".into(),
            changelog: ChangelogConfig {
                output: "CHANGELOG.md".into(),
                ..ChangelogConfig::default()
            },
            ..ReleaseConfig::default()
        };
        verify(&process, &cfg, "1.0.0")
    }

    #[test]
    fn release_accepts_matching_channels() -> Result<()> {
        check("", None)
    }

    #[test]
    fn npm_cannot_mask_a_conflicting_release_field() {
        for package in [
            r#"{"name":"@kithara/player","version":"2.0.0","version":"1.0.0"}"#,
            r#"{"name":"other","name":"@kithara/player","version":"1.0.0"}"#,
        ] {
            let error = check("", Some(package)).expect_err("ambiguous package");
            let message = format!("{error:#}");
            assert!(message.contains("web/package.json"), "{message}");
            assert!(message.contains("duplicate field"), "{message}");
        }
    }

    #[test]
    fn release_reports_each_channel_that_drifted() {
        for channel in [
            "Cargo.toml",
            "Package.swift",
            "web/package.json",
            "CHANGELOG.md",
            "kithara",
            "kithara-okhttp",
        ] {
            let error = check(channel, None).expect_err("version mismatch");
            let message = format!("{error:#}");
            assert!(message.contains(channel), "{message}");
            assert!(message.contains("1.1.0"), "{message}");
        }
    }

    #[test]
    fn an_old_entry_cannot_hide_a_newer_release() {
        let changelog = "## [Unreleased]\n## [2.0.0]\n- New\n## [1.0.0]\n- Old\n";
        assert!(check_changelog(changelog, "1.0.0").is_err());
    }

    #[test]
    fn changelog_requires_a_release_with_notes() {
        for text in ["## [Unreleased]\n", "## [1.0.0]\n\n## [0.9.0]\n- Older\n"] {
            assert!(check_changelog(text, "1.0.0").is_err());
        }
    }

    #[test]
    fn android_requires_one_version_per_publication() {
        let core = "com.kithara:kithara:1.0.0";
        let adapter = "com.kithara:kithara-okhttp:1.0.0";
        for output in [
            String::new(),
            core.to_owned(),
            format!("{adapter}\n{core}\n{core}"),
        ] {
            assert!(check_android(&output, "1.0.0").is_err());
        }
    }

    #[test]
    fn release_checks_the_coordinate_inside_each_aar() -> Result<()> {
        let root = Path::new(".");
        let check = |core: &str, adapter: &str| {
            let replies = Recording::default()
                .with_reply(
                    &["unzip", "-p", "kithara.aar", "META-INF/kithara/coordinate"],
                    core,
                )
                .with_reply(
                    &[
                        "unzip",
                        "-p",
                        "kithara-okhttp.aar",
                        "META-INF/kithara/coordinate",
                    ],
                    adapter,
                );
            check_archives(
                &Process::recording(root, replies),
                "unzip",
                Path::new(""),
                "1.0.0",
            )
        };
        let core = "com.kithara:kithara:1.0.0";
        let adapter = "com.kithara:kithara-okhttp:1.0.0";
        check(core, adapter)?;
        assert!(check(adapter, core).is_err());
        assert!(check("", adapter).is_err());
        assert!(check(core, "com.kithara:kithara-okhttp:1.1.0").is_err());
        Ok(())
    }
}
