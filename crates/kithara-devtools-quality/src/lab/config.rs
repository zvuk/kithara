use std::{
    collections::BTreeSet,
    path::{Component, Path},
};

use anyhow::{Result, bail};
use kithara_devtools_context::{common::project::load_config, consts::BASELINE_SCHEMA_VERSION};
use serde::Deserialize;

use super::manifest::{Profile, Tool};
use crate::consts;

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct QualityLabConfig {
    pub(super) profiles: Profiles,
    pub(super) output_dir: String,
    pub(super) tools: Tools,
    pub(super) schema_version: u32,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Profiles {
    #[serde(rename = "audio-callback-tails")]
    pub(super) audio_callback_tails: ProfileConfig,
    pub(super) coverage: ProfileConfig,
    pub(super) manual: ProfileConfig,
    pub(super) scheduled: ProfileConfig,
}

impl Profiles {
    pub(super) const fn get(&self, profile: Profile) -> &ProfileConfig {
        match profile {
            Profile::Coverage => &self.coverage,
            Profile::Scheduled => &self.scheduled,
            Profile::Manual => &self.manual,
            Profile::AudioCallbackTails => &self.audio_callback_tails,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct ProfileConfig {
    pub(super) tools: Vec<Tool>,
    pub(super) timeout_secs: u64,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Tools {
    #[serde(rename = "cargo-crap")]
    cargo_crap: ToolConfig,
    #[serde(rename = "cargo-dupes")]
    cargo_dupes: ToolConfig,
    cha: ToolConfig,
    pmat: ToolConfig,
    rustqual: ToolConfig,
}

impl Tools {
    pub(super) const fn get(&self, tool: Tool) -> &ToolConfig {
        match tool {
            Tool::CargoCrap => &self.cargo_crap,
            Tool::Cha => &self.cha,
            Tool::Rustqual => &self.rustqual,
            Tool::CargoDupes => &self.cargo_dupes,
            Tool::Pmat => &self.pmat,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolConfig {
    pub(super) version: String,
    pub(super) timeout_secs: u64,
}

impl QualityLabConfig {
    pub(super) fn load(workspace_root: &Path) -> Result<Self> {
        let path = workspace_root.join(consts::QUALITY_LAB_CONFIG_REL);
        load_config(&path, "Quality Lab config", Self::validate)
    }

    fn validate(&self) -> Result<()> {
        if self.schema_version != BASELINE_SCHEMA_VERSION {
            bail!(
                "unsupported Quality Lab config schema {}; expected {SCHEMA_VERSION}",
                self.schema_version,
                SCHEMA_VERSION = BASELINE_SCHEMA_VERSION
            );
        }
        if self.output_dir.trim().is_empty() {
            bail!("Quality Lab output_dir must not be empty");
        }
        let output = Path::new(&self.output_dir);
        if output.is_absolute()
            || output
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
            || output.components().next() != Some(Component::Normal("target".as_ref()))
        {
            bail!("Quality Lab output_dir must be a relative path below target/");
        }
        for profile in [
            Profile::Coverage,
            Profile::Scheduled,
            Profile::Manual,
            Profile::AudioCallbackTails,
        ] {
            let config = self.profiles.get(profile);
            if config.timeout_secs == 0 {
                bail!("Quality Lab profile `{profile}` timeout_secs must be positive");
            }
            let unique = config.tools.iter().copied().collect::<BTreeSet<_>>();
            if unique.len() != config.tools.len() {
                bail!("Quality Lab profile `{profile}` contains duplicate tools");
            }
        }
        if !self.profiles.audio_callback_tails.tools.is_empty() {
            bail!("Quality Lab audio-callback-tails profile must not configure external tools");
        }
        for tool in Tool::ALL {
            let config = self.tools.get(tool);
            if config.timeout_secs == 0 {
                bail!("Quality Lab tool `{tool}` timeout_secs must be positive");
            }
            if config.version.trim().is_empty() {
                bail!("Quality Lab tool `{tool}` version must not be empty");
            }
        }
        if self.profiles.coverage.tools != [Tool::CargoCrap] {
            bail!("Quality Lab coverage profile must contain only cargo-crap");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn loads_valid_config() {
        let temp = tempdir().expect("tempdir");
        fs::create_dir(temp.path().join(".config")).expect("config dir");
        fs::write(
            temp.path().join(consts::QUALITY_LAB_CONFIG_REL),
            consts::VALID_CONFIG,
        )
        .expect("config");

        let config = QualityLabConfig::load(temp.path()).expect("valid config");

        assert_eq!(config.profiles.scheduled.tools.len(), 3);
        assert_eq!(config.tools.get(Tool::Rustqual).version, "1.8.1");
    }

    #[test]
    fn rejects_missing_config() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join(consts::QUALITY_LAB_CONFIG_REL);

        let error = QualityLabConfig::load(temp.path()).expect_err("missing config must fail");

        assert_eq!(
            error.to_string(),
            format!("read Quality Lab config: {}", path.display())
        );
    }

    #[test]
    fn rejects_malformed_config() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join(consts::QUALITY_LAB_CONFIG_REL);
        fs::create_dir(temp.path().join(".config")).expect("config dir");
        fs::write(&path, "[profiles").expect("config");

        let error = QualityLabConfig::load(temp.path()).expect_err("malformed config must fail");

        assert_eq!(
            error.to_string(),
            format!("parse Quality Lab config: {}", path.display())
        );
    }

    #[test]
    fn rejects_unknown_config_keys() {
        let temp = tempdir().expect("tempdir");
        fs::create_dir(temp.path().join(".config")).expect("config dir");
        fs::write(
            temp.path().join(consts::QUALITY_LAB_CONFIG_REL),
            consts::VALID_CONFIG
                .replace("schema_version = 1", "schema_version = 1\nmystery = true"),
        )
        .expect("config");

        let error = QualityLabConfig::load(temp.path()).expect_err("unknown key must fail");

        assert!(error.to_string().contains("parse Quality Lab config"));
    }

    #[test]
    fn coverage_profile_has_one_canonical_owner() {
        let temp = tempdir().expect("tempdir");
        fs::create_dir(temp.path().join(".config")).expect("config dir");
        fs::write(
            temp.path().join(consts::QUALITY_LAB_CONFIG_REL),
            consts::VALID_CONFIG.replace(
                "tools = [\"cargo-crap\"]",
                "tools = [\"cargo-crap\", \"cha\"]",
            ),
        )
        .expect("config");

        let error = QualityLabConfig::load(temp.path()).expect_err("mixed coverage must fail");

        assert!(
            error
                .to_string()
                .contains("coverage profile must contain only cargo-crap")
        );
    }
}
