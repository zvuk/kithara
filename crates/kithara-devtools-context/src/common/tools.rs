use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::project::ProjectConfig;

/// External tool overrides keyed by role name.
#[derive(Debug, Default, Deserialize, Clone)]
#[serde(transparent)]
pub struct ToolsConfig {
    roles: BTreeMap<String, ToolEntry>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct ToolEntry {
    pub install_hint: String,
    /// Key in `.config/ci-pins.toml` `[cargo_tools]` (empty for system tools).
    pub pin: String,
    pub program: String,
}

impl ToolsConfig {
    #[must_use]
    pub fn install_hint<'a>(&'a self, role: &str, fallback: &'a str) -> &'a str {
        self.roles
            .get(role)
            .map(|entry| entry.install_hint.as_str())
            .filter(|hint| !hint.is_empty())
            .unwrap_or(fallback)
    }

    /// Load `[tools]` from project config.
    /// # Errors
    /// Returns read or parse errors.
    pub fn load(workspace_root: &Path) -> Result<Self> {
        let mut table = ProjectConfig::load_document(workspace_root)?;
        table.remove("tools").map_or_else(
            || Ok(Self::default()),
            |tools| tools.try_into().context("parse project tools config"),
        )
    }

    pub fn pinned_roles(&self) -> impl Iterator<Item = (&str, &str)> {
        self.roles.iter().filter_map(|(role, entry)| {
            (!entry.pin.is_empty()).then_some((role.as_str(), entry.pin.as_str()))
        })
    }

    #[must_use]
    pub fn program<'a>(&'a self, role: &'a str) -> &'a str {
        self.roles
            .get(role)
            .map(|entry| entry.program.as_str())
            .filter(|program| !program.is_empty())
            .unwrap_or(role)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(contents: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("project directory");
        std::fs::create_dir(root.path().join(".config")).expect("config directory");
        std::fs::write(
            root.path().join(crate::consts::PROJECT_CONFIG_REL),
            contents,
        )
        .expect("project config");
        root
    }

    #[test]
    fn loading_tools_does_not_parse_unrelated_project_settings() {
        let root = project("include = ['tools.toml']\n[tools.kache]\npin = 'kache'\n");
        std::fs::write(
            root.path().join(".config/tools.toml"),
            "[tools.kache]\nprogram = '/pinned tools/kache'\n[stress.modes.future]\nfuture_budget = 1\n",
        )
        .expect("tools fragment");

        assert!(ProjectConfig::load(root.path()).is_err());
        let tools = ToolsConfig::load(root.path()).expect("tools settings are independent");
        assert_eq!(tools.program("kache"), "/pinned tools/kache");
        assert_eq!(
            tools.pinned_roles().collect::<Vec<_>>(),
            [("kache", "kache")]
        );
    }

    #[test]
    fn loading_tools_preserves_missing_configuration_defaults() {
        let absent = tempfile::tempdir().expect("project without config");
        assert_eq!(
            ToolsConfig::load(absent.path()).unwrap().program("kache"),
            "kache"
        );
        for contents in ["", "[stress.modes.future]\nfuture_budget = 1\n"] {
            let root = project(contents);
            assert_eq!(
                ToolsConfig::load(root.path()).unwrap().program("kache"),
                "kache"
            );
        }
    }

    #[test]
    fn loading_tools_rejects_invalid_owned_settings_and_toml() {
        for contents in [
            "tools = 7",
            "[tools.kache]\nprogram = 7",
            "[tools.kache]\nfuture_program = 'kache'",
            "[stress",
        ] {
            let root = project(contents);
            assert!(ToolsConfig::load(root.path()).is_err(), "{contents}");
        }
    }

    #[test]
    fn an_unlisted_role_resolves_to_its_own_name() {
        let tools = ToolsConfig::default();

        assert_eq!(tools.program("ast-grep"), "ast-grep");
    }

    #[test]
    fn an_unconfigured_role_keeps_the_compiled_install_hint() {
        let tools = ToolsConfig::default();

        assert_eq!(
            tools.install_hint("typos", "cargo install typos-cli"),
            "cargo install typos-cli"
        );
    }

    #[test]
    fn a_configured_install_hint_wins_over_the_compiled_one() {
        let tools: ToolsConfig = toml::from_str(
            r#"
            [typos]
            install_hint = "brew install typos-cli"
            "#,
        )
        .expect("the tools table parses");

        assert_eq!(
            tools.install_hint("typos", "cargo install typos-cli"),
            "brew install typos-cli"
        );
    }

    #[test]
    fn a_listed_role_resolves_to_its_configured_program() {
        let tools: ToolsConfig = toml::from_str(
            r#"
            [ast-grep]
            program = "/opt/pinned/bin/ast-grep"
            install_hint = "cargo install ast-grep --locked"
            pin = "ast-grep"
            "#,
        )
        .expect("the tools table parses");

        assert_eq!(tools.program("ast-grep"), "/opt/pinned/bin/ast-grep");
        assert_eq!(
            tools.pinned_roles().collect::<Vec<_>>(),
            vec![("ast-grep", "ast-grep")]
        );
    }

    #[test]
    fn an_entry_without_a_program_still_resolves_to_the_role_name() {
        let tools: ToolsConfig = toml::from_str(
            r#"
            [typos]
            install_hint = "cargo install typos-cli"
            "#,
        )
        .expect("the tools table parses");

        assert_eq!(tools.program("typos"), "typos");
        assert_eq!(tools.pinned_roles().count(), 0);
    }

    #[test]
    fn an_unknown_key_inside_a_role_is_refused() {
        let error = toml::from_str::<ToolsConfig>(
            r#"
            [ast-grep]
            programme = "ast-grep"
            "#,
        )
        .expect_err("an unknown key must be refused, not ignored");

        assert!(error.to_string().contains("programme"));
    }
}
