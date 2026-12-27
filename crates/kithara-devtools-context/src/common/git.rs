use std::{env, process::Command};

use anyhow::Result;

use super::tools::ToolsConfig;

#[must_use]
pub fn program(tools: &ToolsConfig) -> &str {
    tools.program("git")
}

#[must_use]
pub fn command(tools: &ToolsConfig) -> Command {
    Command::new(program(tools))
}

/// Resolve Git from the invoking workspace, independent of the target repository.
///
/// # Errors
/// Returns an error if the working directory or tool settings are unreadable.
pub fn workspace_command() -> Result<Command> {
    let cwd = env::current_dir()?;
    for root in cwd.ancestors() {
        if root.join(crate::consts::PROJECT_CONFIG_REL).try_exists()? {
            return Ok(command(&ToolsConfig::load(root)?));
        }
        if root.join(".git").try_exists()? {
            break;
        }
    }
    Ok(command(&ToolsConfig::default()))
}

/// True when `value` is a 40-character lowercase or uppercase hex Git object name.
#[must_use]
pub fn is_valid_git_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::is_valid_git_sha;
    use crate::common::tools::ToolsConfig;

    #[test]
    fn is_valid_git_sha_accepts_forty_hex_digits() {
        assert!(is_valid_git_sha(&"a".repeat(40)));
        assert!(!is_valid_git_sha(&"a".repeat(39)));
        assert!(!is_valid_git_sha(&format!("{}g", "a".repeat(39))));
    }

    #[test]
    fn git_uses_configured_program() {
        let tools: ToolsConfig = toml::from_str("[git]\nprogram = '/tools/custom git'").unwrap();
        assert_eq!(super::command(&tools).get_program(), "/tools/custom git");
    }
}
