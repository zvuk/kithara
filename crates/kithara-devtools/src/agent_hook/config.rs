use std::collections::BTreeSet;

use anyhow::{Result, bail};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentHookConfig {
    pub destructive_git_override_env: String,
    pub routes: Vec<HookRoute>,
}

impl AgentHookConfig {
    /// Validate the agent hook configuration with the default `agent_hook` prefix.
    ///
    /// # Errors
    /// Returns an error if required fields are empty, routes are duplicate, or
    /// a route pairs an incompatible handler.
    pub fn validate(&self) -> Result<()> {
        self.validate_with_prefix("agent_hook")
    }

    /// Validate the agent hook configuration using `prefix` in error messages.
    ///
    /// # Errors
    /// Returns an error if required fields are empty, routes are duplicate, or
    /// a route pairs an incompatible handler.
    pub fn validate_with_prefix(&self, prefix: &str) -> Result<()> {
        if self.destructive_git_override_env.is_empty() {
            bail!("{prefix}.destructive_git_override_env must not be empty");
        }
        if self.routes.is_empty() {
            bail!("{prefix}.routes must not be empty");
        }
        let mut routes = BTreeSet::new();
        for route in &self.routes {
            let compatible = matches!(
                (route.event, route.tool_kind, route.handler),
                (
                    HookEvent::PreToolUse,
                    HookToolKind::Shell,
                    HookHandler::CommandGuard
                ) | (
                    HookEvent::PostToolUse,
                    HookToolKind::FileEdit,
                    HookHandler::FormatEditedPaths
                )
            );
            if !compatible {
                bail!(
                    "{prefix} route {:?}/{:?} is incompatible with handler {:?}",
                    route.event,
                    route.tool_kind,
                    route.handler
                );
            }
            if !routes.insert((route.event, route.tool_kind)) {
                bail!(
                    "{prefix}.routes contains a duplicate {:?}/{:?} route",
                    route.event,
                    route.tool_kind
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum HookToolKind {
    Shell,
    FileEdit,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum HookHandler {
    CommandGuard,
    FormatEditedPaths,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookRoute {
    pub event: HookEvent,
    pub tool_kind: HookToolKind,
    pub handler: HookHandler,
}
