use std::{
    collections::BTreeSet,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use kithara_devtools::common::project::load_config;
use reqwest::Url;
use serde::Deserialize;
use tracing::info;

use super::{
    model::{regular_file, simple_branch, simple_repository, validate_sha},
    reconcile::Bridge,
};
use crate::ci::config::default_log_limit_bytes;

#[derive(Debug, Args)]
pub(crate) struct BridgeArgs {
    #[command(subcommand)]
    command: BridgeCommand,
}

#[derive(Debug, Subcommand)]
enum BridgeCommand {
    /// Reserve a trusted placement for an open pull request.
    Place {
        #[arg(long, env = "KITHARA_BRIDGE_CONFIG")]
        config: PathBuf,
        /// Shared request with the exact source, recorded base and trees.
        #[arg(long)]
        request: PathBuf,
        /// Operator-owned placement policy for the recorded base.
        #[arg(long)]
        policy: PathBuf,
        /// Operator-qualified runner IDs by abstract pool, provider and platform.
        #[arg(long)]
        routes: PathBuf,
        /// Maximum time from admission until assigned work starts.
        #[arg(long)]
        queue_seconds: NonZeroU64,
        /// Explicitly omit hosted control when GitHub has no assignments.
        #[arg(long)]
        no_github_control: bool,
    },
    /// Restore native admission and retain the current placement receipt.
    RestoreNative {
        #[arg(long, env = "KITHARA_BRIDGE_CONFIG")]
        config: PathBuf,
        #[arg(long)]
        github_sha: String,
        #[arg(long)]
        base_sha: String,
        #[arg(long)]
        attempt: u64,
    },
    /// Validate configuration and secret file references without network access.
    Validate {
        /// Bridge configuration file.
        #[arg(long, env = "KITHARA_BRIDGE_CONFIG")]
        config: PathBuf,
    },
    /// Reconcile both repository heads once and exit.
    Reconcile {
        /// Bridge configuration file.
        #[arg(long, env = "KITHARA_BRIDGE_CONFIG")]
        config: PathBuf,
        /// Optional bridge log file rotated in place before reconciliation.
        #[arg(long)]
        log_file: Option<PathBuf>,
        /// Maximum log file size in bytes before rotation.
        #[arg(long, default_value_t = default_log_limit_bytes())]
        log_limit_bytes: u64,
    },
    /// Retry one terminal verification identified by its exact head and base.
    Retry {
        /// Bridge configuration file.
        #[arg(long, env = "KITHARA_BRIDGE_CONFIG")]
        config: PathBuf,
        /// Exact GitHub pull-request head SHA.
        #[arg(long)]
        github_sha: String,
        /// Exact synchronized base SHA used by the verification.
        #[arg(long)]
        base_sha: String,
    },
    /// Re-admit a settled head on the current synchronized default-branch base.
    Readmit {
        /// Bridge configuration file.
        #[arg(long, env = "KITHARA_BRIDGE_CONFIG")]
        config: PathBuf,
        /// Exact GitHub pull-request head SHA.
        #[arg(long)]
        github_sha: String,
        /// Expected synchronized base, checked against both default branches.
        #[arg(long)]
        base_sha: String,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BridgeConfig {
    pub(super) github_repo: String,
    pub(super) github_token_file: PathBuf,
    pub(super) gitlab_url: Url,
    pub(super) gitlab_project_id: u64,
    pub(super) gitlab_project_path: String,
    pub(super) gitlab_username: String,
    pub(super) gitlab_token_file: PathBuf,
    /// Separate default branches (GitLab uses `develop`; GitHub uses `main`).
    pub(super) github_branch: String,
    pub(super) gitlab_branch: String,
    pub(super) state_dir: PathBuf,
    /// Numeric GitHub user IDs or `$VAR_NAME` GitLab refs allowed to run on GitLab.
    #[serde(default)]
    pub(super) trusted_authors: Vec<TrustedAuthorValue>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
pub(super) enum TrustedAuthorValue {
    Id(u64),
    Text(String),
}

impl BridgeConfig {
    fn load(path: &Path) -> Result<Self> {
        load_config(path, "bridge config", Self::validate)
    }

    fn validate(&self) -> Result<()> {
        if !simple_repository(&self.github_repo) {
            bail!("github_repo must use a safe owner/name form");
        }
        if !simple_repository(&self.gitlab_project_path) {
            bail!("gitlab_project_path must use a safe group/name form");
        }
        if self.gitlab_project_id == 0 {
            bail!("GitLab project id must be positive");
        }
        for (label, path) in [
            ("GitHub token", &self.github_token_file),
            ("GitLab token", &self.gitlab_token_file),
        ] {
            if !regular_file(path) {
                bail!("{label} not found: {}", path.display());
            }
        }
        if self.gitlab_url.scheme() != "https"
            || self.gitlab_url.host_str().is_none()
            || !self.gitlab_url.username().is_empty()
            || self.gitlab_url.password().is_some()
            || self.gitlab_url.query().is_some()
            || self.gitlab_url.fragment().is_some()
        {
            bail!("gitlab_url must be an HTTPS origin without credentials or query");
        }
        for (label, branch) in [
            ("github_branch", &self.github_branch),
            ("gitlab_branch", &self.gitlab_branch),
        ] {
            if !simple_branch(branch) {
                bail!("{label} must be one simple branch name");
            }
        }
        if self.gitlab_username.is_empty()
            || !self
                .gitlab_username
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            bail!("gitlab_username contains unsupported characters");
        }
        if !self.state_dir.is_absolute()
            || self.state_dir.parent().is_none()
            || self.state_dir.parent() == Some(Path::new("/"))
        {
            bail!("state_dir must be an absolute path below a dedicated directory");
        }
        for entry in &self.trusted_authors {
            parse_trusted_author_value(entry)?;
        }
        Ok(())
    }

    pub(super) fn gitlab_origin(&self) -> String {
        self.gitlab_url.as_str().trim_end_matches('/').to_string()
    }

    pub(super) fn gitlab_pipeline_url(&self, pipeline_id: u64) -> String {
        format!(
            "{}/{}/-/pipelines/{pipeline_id}",
            self.gitlab_origin(),
            self.gitlab_project_path
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TrustedAuthorEntry<'a> {
    Id(u64),
    GitlabVariable(&'a str),
}

fn parse_author_id(raw: &str) -> Result<u64> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("trusted_authors user id {raw:?} must be a positive numeric GitHub user id");
    }
    let id = raw
        .parse::<u64>()
        .with_context(|| format!("parsing trusted_authors user id {raw:?}"))?;
    if id == 0 {
        bail!("trusted_authors user id must be positive");
    }
    Ok(id)
}

pub(super) fn parse_trusted_author_value(
    value: &TrustedAuthorValue,
) -> Result<TrustedAuthorEntry<'_>> {
    match value {
        TrustedAuthorValue::Id(0) => bail!("trusted_authors user id must be positive"),
        TrustedAuthorValue::Id(id) => Ok(TrustedAuthorEntry::Id(*id)),
        TrustedAuthorValue::Text(entry) => {
            if let Some(name) = entry.strip_prefix('$') {
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    bail!(
                        "trusted_authors variable {entry:?} must use ASCII letters, digits, or _"
                    );
                }
                return Ok(TrustedAuthorEntry::GitlabVariable(name));
            }
            parse_author_id(entry).map(TrustedAuthorEntry::Id)
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct TrustedAuthors {
    ids: BTreeSet<u64>,
    #[field(get = is_incomplete, vis = "pub(super)")]
    incomplete: bool,
}

impl TrustedAuthors {
    pub(super) fn contains(&self, author_id: u64) -> bool {
        self.ids.contains(&author_id)
    }

    pub(super) fn resolve(
        entries: &[TrustedAuthorValue],
        mut fetch_variable: impl FnMut(&str) -> Result<Option<String>>,
    ) -> Result<Self> {
        let mut ids = BTreeSet::new();
        let mut incomplete = false;
        let mut seen_variables = BTreeSet::new();
        for entry in entries {
            match parse_trusted_author_value(entry)? {
                TrustedAuthorEntry::Id(id) => {
                    ids.insert(id);
                }
                TrustedAuthorEntry::GitlabVariable(name) => {
                    if !seen_variables.insert(name) {
                        continue;
                    }
                    let Some(raw) = fetch_variable(name)? else {
                        incomplete = true;
                        continue;
                    };
                    for token in raw
                        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, ',' | ';'))
                        .filter(|token| !token.is_empty())
                    {
                        ids.insert(parse_author_id(token)?);
                    }
                }
            }
        }
        Ok(Self { ids, incomplete })
    }
}

/// Secret file paths read from `config` for installer ownership checks.
pub(crate) fn secret_files(config: &Path) -> Result<[PathBuf; 2]> {
    let config = BridgeConfig::load(config)?;
    Ok([config.github_token_file, config.gitlab_token_file])
}

pub(crate) fn run(args: &BridgeArgs) -> Result<()> {
    match &args.command {
        BridgeCommand::Place {
            config,
            request,
            policy,
            routes,
            queue_seconds,
            no_github_control,
        } => Bridge::new(BridgeConfig::load(config)?)?.place(
            serde_json::from_slice(&std::fs::read(request)?)?,
            &serde_json::from_slice(&std::fs::read(policy)?)?,
            &serde_json::from_slice(&std::fs::read(routes)?)?,
            *queue_seconds,
            !no_github_control,
        ),
        BridgeCommand::RestoreNative {
            config,
            github_sha,
            base_sha,
            attempt,
        } => {
            Bridge::new(BridgeConfig::load(config)?)?.restore_native(github_sha, base_sha, *attempt)
        }
        BridgeCommand::Validate { config } => {
            BridgeConfig::load(config)?;
            Ok(())
        }
        BridgeCommand::Reconcile {
            config,
            log_file,
            log_limit_bytes,
        } => Bridge::new(BridgeConfig::load(config)?)?
            .reconcile_once(log_file.as_deref().map(|path| (path, *log_limit_bytes))),
        BridgeCommand::Retry {
            config,
            github_sha,
            base_sha,
        } => {
            if !validate_sha(github_sha) || !validate_sha(base_sha) {
                bail!("github-sha and base-sha must be full 40-character commit SHAs");
            }
            let config = BridgeConfig::load(config)?;
            let entry = Bridge::new(config)?.retry(github_sha, base_sha)?;
            info!(
                %github_sha,
                %base_sha,
                attempt = entry.attempt,
                pipeline_id = ?entry.pipeline_id,
                "terminal verification reserved for exact-key retry"
            );
            Ok(())
        }
        BridgeCommand::Readmit {
            config,
            github_sha,
            base_sha,
        } => {
            if !validate_sha(github_sha) || !validate_sha(base_sha) {
                bail!("github-sha and base-sha must be full 40-character commit SHAs");
            }
            let entry = Bridge::new(BridgeConfig::load(config)?)?.readmit(github_sha, base_sha)?;
            info!(
                %github_sha,
                %base_sha,
                attempt = entry.attempt,
                state = ?entry.state,
                pipeline_id = ?entry.pipeline_id,
                "verification admitted on the synchronized current base"
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use anyhow::bail;
    use clap::Parser;

    use super::{BridgeConfig, TrustedAuthorValue, TrustedAuthors};
    use crate::Cli;

    fn example() -> String {
        let path = crate::testing::workspace::root().join(".config/bridge/config.example.toml");
        std::fs::read_to_string(path).unwrap()
    }

    fn config_with_temp_tokens(extra: &str) -> (tempfile::TempDir, BridgeConfig) {
        let directory = tempfile::tempdir().unwrap();
        let text = substitute_temp_tokens(&directory, &format!("{}{}", example(), extra));
        let config = toml::from_str::<BridgeConfig>(&text).unwrap();
        (directory, config)
    }

    fn substitute_temp_tokens(directory: &tempfile::TempDir, text: &str) -> String {
        let github = directory.path().join("github.token");
        let gitlab = directory.path().join("gitlab.token");
        std::fs::write(&github, "token\n").unwrap();
        std::fs::write(&gitlab, "token\n").unwrap();
        text.replace("/path/to/github-token", github.to_str().unwrap())
            .replace("/path/to/gitlab-token", gitlab.to_str().unwrap())
            .replace(
                "/path/to/bridge-state",
                directory.path().join("state").to_str().unwrap(),
            )
    }

    fn write_config_with_temp_tokens(text: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let text = substitute_temp_tokens(&directory, text);
        let path = directory.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        (directory, path)
    }

    #[test]
    fn bridge_config_load_reports_a_missing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.toml");
        let error = BridgeConfig::load(&path).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("read bridge config: {}", path.display())
        );
    }

    #[test]
    fn bridge_config_load_reports_malformed_toml() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, "[gitlab").unwrap();
        let error = BridgeConfig::load(&path).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("parse bridge config: {}", path.display())
        );
    }

    #[test]
    fn bridge_config_load_reports_validation_failure() {
        let (_directory, path) = write_config_with_temp_tokens(&example().replace(
            "github_repo = \"zvuk/kithara\"",
            "github_repo = \"no-slash\"",
        ));
        let error = BridgeConfig::load(&path).unwrap_err();
        assert_eq!(
            error.to_string(),
            "github_repo must use a safe owner/name form"
        );
    }

    #[test]
    fn bridge_config_load_accepts_a_complete_config() {
        let (_directory, path) = write_config_with_temp_tokens(&example());
        let config = BridgeConfig::load(&path).unwrap();
        assert_eq!(config.github_repo, "zvuk/kithara");
    }

    #[test]
    fn pipeline_url_has_one_slash_after_a_trailing_slash_origin() {
        let mut config = toml::from_str::<BridgeConfig>(&example()).unwrap();
        config.gitlab_url = "https://gitlab.example/".parse().unwrap();
        config.gitlab_project_path = "team/audio".into();

        assert_eq!(
            config.gitlab_pipeline_url(42),
            "https://gitlab.example/team/audio/-/pipelines/42"
        );
    }

    #[test]
    fn trusted_authors_come_from_the_host_configuration_and_default_to_none() {
        let none = toml::from_str::<BridgeConfig>(&example()).unwrap();
        assert!(none.trusted_authors.is_empty());

        let (_directory, listed) = config_with_temp_tokens(
            "trusted_authors = [12345, \"67890\", \"$TRUSTED_AUTHOR_IDS\"]\n",
        );
        listed.validate().unwrap();
        assert_eq!(
            listed.trusted_authors,
            [
                TrustedAuthorValue::Id(12345),
                TrustedAuthorValue::Text("67890".into()),
                TrustedAuthorValue::Text("$TRUSTED_AUTHOR_IDS".into()),
            ]
        );
    }

    #[test]
    fn trusted_authors_validation_rejects_malformed_and_login_entries() {
        for raw in [
            "[\"gerasim13\"]",
            "[0]",
            "[\"0\"]",
            "[\"+123\"]",
            "[\"\"]",
            "[\"   \"]",
            "[\"bad id\"]",
            "[\"$\"]",
            "[\"$BAD-NAME\"]",
            "[\"$../secret\"]",
        ] {
            let (_directory, config) =
                config_with_temp_tokens(&format!("trusted_authors = {raw}\n"));
            assert!(config.validate().is_err(), "accepted {raw}");
        }
    }

    #[test]
    fn trusted_authors_resolve_merges_literals_and_gitlab_variables() {
        let entries = vec![
            TrustedAuthorValue::Id(101),
            TrustedAuthorValue::Text("202".to_owned()),
            TrustedAuthorValue::Text("$TRUSTED_AUTHOR_IDS".to_owned()),
            TrustedAuthorValue::Text("$TRUSTED_AUTHOR_IDS".to_owned()),
            TrustedAuthorValue::Text("$EXTRA_IDS".to_owned()),
        ];
        let mut fetches = Vec::new();
        let resolved = TrustedAuthors::resolve(&entries, |key| {
            fetches.push(key.to_owned());
            match key {
                "TRUSTED_AUTHOR_IDS" => Ok(Some("303, 404\n505; 606".to_owned())),
                "EXTRA_IDS" => Ok(Some("707".to_owned())),
                other => bail!("unexpected variable {other}"),
            }
        })
        .unwrap();

        assert_eq!(fetches, ["TRUSTED_AUTHOR_IDS", "EXTRA_IDS"]);
        assert!(!resolved.is_incomplete());
        for id in [101, 202, 303, 404, 505, 606, 707] {
            assert!(resolved.contains(id), "{id}");
        }
        assert!(!resolved.contains(999));
    }

    #[test]
    fn trusted_authors_resolve_rejects_non_numeric_or_recursive_variable_tokens() {
        for bad in ["alice", "0", "+42", "$NESTED_VAR"] {
            let entries = vec![TrustedAuthorValue::Text("$TRUSTED_AUTHOR_IDS".to_owned())];
            let error =
                TrustedAuthors::resolve(&entries, |_| Ok(Some(format!("101, {bad}")))).unwrap_err();
            assert!(error.to_string().contains("trusted_authors"), "{error}");
        }
    }

    #[test]
    fn trusted_authors_resolve_marks_missing_gitlab_variable_incomplete_and_propagates_errors() {
        let entries = vec![
            TrustedAuthorValue::Id(101),
            TrustedAuthorValue::Text("$TRUSTED_AUTHOR_IDS".to_owned()),
        ];
        let missing = TrustedAuthors::resolve(&entries, |_| Ok(None)).unwrap();
        assert!(missing.contains(101));
        assert!(!missing.contains(202));
        assert!(missing.is_incomplete());

        let present_empty = TrustedAuthors::resolve(&entries, |_| Ok(Some(String::new()))).unwrap();
        assert!(present_empty.contains(101));
        assert!(!present_empty.is_incomplete());

        let error = TrustedAuthors::resolve(&entries, |_| bail!("HTTP 403 Forbidden")).unwrap_err();
        assert!(error.to_string().contains("403"), "{error}");
    }

    #[test]
    fn bridge_config_trusts_the_platform_store_only() {
        toml::from_str::<BridgeConfig>(&example()).unwrap();
        let with_ca = format!("{}gitlab_ca_file = \"/path/to/ca.crt\"\n", example());
        assert!(
            toml::from_str::<BridgeConfig>(&with_ca).is_err(),
            "bridge config must reject a private CA instead of silently ignoring it"
        );
    }

    #[test]
    fn the_installer_is_handed_both_tokens_from_the_bridge_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let github = directory.path().join("github.token");
        let gitlab = directory.path().join("gitlab.token");
        std::fs::write(&github, "token\n").unwrap();
        std::fs::write(&gitlab, "token\n").unwrap();
        let config = directory.path().join("config.toml");
        std::fs::write(
            &config,
            example()
                .replace("/path/to/github-token", github.to_str().unwrap())
                .replace("/path/to/gitlab-token", gitlab.to_str().unwrap())
                .replace(
                    "/path/to/bridge-state",
                    directory.path().join("state").to_str().unwrap(),
                ),
        )
        .unwrap();

        assert_eq!(super::secret_files(&config).unwrap(), [github, gitlab]);
    }

    #[test]
    fn bridge_requires_an_explicit_operation() {
        assert!(Cli::try_parse_from(["xtask", "ci", "bridge"]).is_err());
        assert!(
            Cli::try_parse_from([
                "xtask",
                "ci",
                "bridge",
                "validate",
                "--config",
                "bridge.toml"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "xtask",
                "ci",
                "bridge",
                "reconcile",
                "--config",
                "bridge.toml"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "xtask",
                "ci",
                "bridge",
                "reconcile",
                "--config",
                "bridge.toml",
                "--log-file",
                "/Volumes/CI/services/bridge/logs/bridge.log",
                "--log-limit-bytes",
                "20000000",
            ])
            .is_ok()
        );
    }

    #[test]
    fn retry_requires_both_exact_key_components() {
        assert!(
            Cli::try_parse_from([
                "xtask",
                "ci",
                "bridge",
                "retry",
                "--config",
                "bridge.toml",
                "--github-sha",
                "0123456789abcdef0123456789abcdef01234567",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "xtask",
                "ci",
                "bridge",
                "retry",
                "--config",
                "bridge.toml",
                "--github-sha",
                "0123456789abcdef0123456789abcdef01234567",
                "--base-sha",
                "89abcdef0123456789abcdef0123456789abcdef",
            ])
            .is_ok()
        );
    }

    #[test]
    fn readmit_requires_a_head_and_an_expected_base() {
        let args = [
            "xtask",
            "ci",
            "bridge",
            "readmit",
            "--config",
            "bridge.toml",
            "--github-sha",
            "0123456789abcdef0123456789abcdef01234567",
        ];
        assert!(Cli::try_parse_from(args).is_err());
        assert!(
            Cli::try_parse_from(
                args.into_iter()
                    .chain(["--base-sha", "89abcdef0123456789abcdef0123456789abcdef"])
            )
            .is_ok()
        );
    }
}
