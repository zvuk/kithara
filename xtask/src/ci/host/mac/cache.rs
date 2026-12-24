use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};

use super::services;
use crate::ci::config::CiConfig;

pub(super) fn launchd(
    config: &CiConfig,
    binary_directory: &Path,
    settings: &str,
) -> Result<String> {
    let root = config.host.host_root.join("services/ci-cache");
    let home = config
        .host
        .host_root
        .join("home")
        .join(&config.host.ci_user);
    let mut environment = budgets(settings)?;
    environment.extend([
        ("HOME".into(), root.join("admin-home").display().to_string()),
        (
            "XDG_CONFIG_HOME".into(),
            root.join("admin-home/.config").display().to_string(),
        ),
        ("RUSTFS_ADDRESS".into(), "127.0.0.1:9000".into()),
        ("RUSTFS_CONSOLE_ENABLE".into(), "false".into()),
        ("CACHE_CLIENT_UID".into(), config.host.ci_uid.to_string()),
        (
            "CACHE_CLIENT_ENDPOINT".into(),
            "http://127.0.0.1:9000".into(),
        ),
    ]);
    let path = std::env::join_paths([
        binary_directory.to_path_buf(),
        config.host.brew_root.join("bin"),
        home.join(".cargo/bin"),
        "/usr/bin".into(),
        "/bin".into(),
        "/usr/sbin".into(),
        "/sbin".into(),
    ])?
    .into_string()
    .map_err(|_| anyhow::anyhow!("native cache PATH is not UTF-8"))?;
    let mut arguments = vec!["/usr/bin/env".to_owned()];
    arguments.extend(
        environment
            .into_iter()
            .map(|(key, value)| format!("{key}={value}")),
    );
    arguments.extend([
        config
            .host
            .host_root
            .join("toolchains/shared-bin/kithara-ci")
            .display()
            .to_string(),
        "ci".into(),
        "cache".into(),
        "serve".into(),
        "--root".into(),
        root.display().to_string(),
    ]);
    Ok(services::launchd(
        "com.zvuk.kithara-ci.cache",
        &arguments.iter().map(String::as_str).collect::<Vec<_>>(),
        &config.host.host_root.join("logs/cache.log"),
        &path,
        "<key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer>\
         <key>SoftResourceLimits</key><dict>\
         <key>NumberOfFiles</key><integer>65536</integer></dict>",
    ))
}

fn budgets(settings: &str) -> Result<BTreeMap<String, String>> {
    let mut environment = BTreeMap::new();
    for line in settings
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let (key, value) = line
            .split_once('=')
            .context("invalid cache environment entry")?;
        if key != "CACHE_SCOPES"
            && key != "CACHE_BUCKET_QUOTA"
            && !key.starts_with("CACHE_BUCKET_QUOTA_")
        {
            continue;
        }
        let value = value.trim();
        let value = if value.starts_with('"') {
            value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .context("unterminated cache environment value")?
        } else {
            value
        };
        ensure!(
            !value.is_empty() && !value.chars().any(char::is_control),
            "invalid cache budget value"
        );
        ensure!(
            environment
                .insert(key.to_owned(), value.to_owned())
                .is_none(),
            "duplicate cache budget"
        );
    }
    for key in ["CACHE_SCOPES", "CACHE_BUCKET_QUOTA"] {
        ensure!(environment.contains_key(key), "native cache requires {key}");
    }
    Ok(environment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_budgets_are_refused() {
        assert!(budgets("CACHE_SCOPES=sample\nCACHE_BUCKET_QUOTA=1GB").is_ok());
        for settings in [
            "CACHE_SCOPES=sample",
            "CACHE_BUCKET_QUOTA=1GB",
            "CACHE_SCOPES=sample\nCACHE_BUCKET_QUOTA=",
            "CACHE_SCOPES=sample\nCACHE_BUCKET_QUOTA=1GB\nCACHE_BUCKET_QUOTA=2GB",
            "CACHE_SCOPES=sample\nCACHE_BUCKET_QUOTA=\"1GB",
        ] {
            assert!(budgets(settings).is_err(), "{settings:?}");
        }
    }
}
