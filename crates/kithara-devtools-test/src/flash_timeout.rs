use std::{ffi::OsString, fs, io::Write as _, path::Path, process::Command};

use anyhow::{Context, Result};
use tempfile::NamedTempFile;

pub(super) fn apply(
    root: &Path,
    config: &str,
    command: &mut Command,
) -> Result<Option<NamedTempFile>> {
    const ENV: &str = "KITHARA_TEST_FLASH_TIMEOUT_SECS";
    let value = command.get_envs().find(|(key, _)| *key == ENV).map_or_else(
        || std::env::var(ENV).ok(),
        |(_, value)| value.and_then(|value| value.to_str()).map(str::to_owned),
    );
    configure(root, config, command, value.as_deref())
}

fn configure(
    root: &Path,
    config: &str,
    command: &mut Command,
    value: Option<&str>,
) -> Result<Option<NamedTempFile>> {
    let Some(secs) = value
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
    else {
        return Ok(None);
    };
    if crate::retried::nextest_profile(command).as_deref() != Some("flash") {
        return Ok(None);
    }
    let mut args = Vec::new();
    let mut source = root.join(config);
    let mut original = command.get_args();
    while let Some(arg) = original.next() {
        if arg == "--" {
            args.push(arg.to_owned());
            args.extend(original.map(OsString::from));
            break;
        } else if arg == "--config-file" {
            source = root.join(original.next().context("missing --config-file path")?);
        } else if let Some(path) = arg
            .to_str()
            .and_then(|arg| arg.strip_prefix("--config-file="))
        {
            source = root.join(path);
        } else {
            args.push(arg.to_owned());
        }
    }
    let mut doc: toml::Value = toml::from_str(
        &fs::read_to_string(&source)
            .with_context(|| format!("read nextest config {}", source.display()))?,
    )?;
    let period = doc
        .get_mut("profile")
        .and_then(|profile| profile.get_mut("flash"))
        .and_then(|flash| flash.get_mut("slow-timeout"))
        .context("Flash profile requires slow-timeout")?;
    if let Some(table) = period.as_table_mut() {
        table.insert("period".to_owned(), toml::Value::String(format!("{secs}s")));
    } else {
        *period = toml::Value::String(format!("{secs}s"));
    }
    let mut generated = NamedTempFile::new()?;
    generated.write_all(toml::to_string(&doc)?.as_bytes())?;
    let at = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    drop(args.splice(
        at..at,
        [
            OsString::from("--config-file"),
            generated.path().as_os_str().to_owned(),
        ],
    ));
    let mut replacement = Command::new(command.get_program());
    replacement.current_dir(root).args(args);
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            replacement.env(key, value);
        } else {
            replacement.env_remove(key);
        }
    }
    *command = replacement;
    Ok(Some(generated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flash_override_changes_only_the_period_and_keeps_the_file_alive() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = fs::read_to_string(root.join(".config/nextest.toml")).unwrap();
        let original: toml::Value = toml::from_str(&source).unwrap();
        for (value, expected) in [
            (None, None),
            (Some("3"), Some("3s")),
            (Some("0"), None),
            (Some("invalid"), None),
            (Some(" 3"), None),
        ] {
            let mut command = Command::new("cargo-nextest");
            command
                .args(["nextest", "run"])
                .env("NEXTEST_PROFILE", "flash");
            let before: Vec<_> = command.get_args().map(OsString::from).collect();
            let config = configure(&root, ".config/nextest.toml", &mut command, value).unwrap();
            if let Some(expected) = expected {
                let config = config.unwrap();
                let path = config.path().to_owned();
                assert!(command.get_args().any(|arg| arg == path.as_os_str()));
                let mut actual: toml::Value =
                    toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
                assert_eq!(
                    actual["profile"]["flash"]["slow-timeout"]["period"].as_str(),
                    Some(expected)
                );
                actual["profile"]["flash"]["slow-timeout"]["period"] =
                    original["profile"]["flash"]["slow-timeout"]["period"].clone();
                assert_eq!(actual, original);
                drop(config);
                assert!(!path.exists());
            } else {
                assert!(config.is_none());
                assert_eq!(
                    command.get_args().map(OsString::from).collect::<Vec<_>>(),
                    before
                );
            }
        }
    }
}
