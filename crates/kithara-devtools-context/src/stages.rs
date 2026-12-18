use crate::common::{
    process::owned_cmd_args,
    scope::{Scope, Tool},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedStage {
    FmtCheck,
    Clippy,
    AstGrep,
    Lint,
    Typos,
    Similarity,
    Orphans,
}

impl SharedStage {
    pub const AUDIT: [Self; 7] = [
        Self::FmtCheck,
        Self::Clippy,
        Self::AstGrep,
        Self::Lint,
        Self::Typos,
        Self::Similarity,
        Self::Orphans,
    ];

    #[must_use]
    pub fn audit_command(self, scope: &Scope) -> StageCommand {
        let (program, mut args) = match self {
            Self::FmtCheck => ("cargo", owned_cmd_args(&["+nightly", "fmt"])),
            Self::Clippy => ("cargo", owned_cmd_args(&["clippy", "--quiet"])),
            Self::AstGrep => ("xtask", owned_cmd_args(&["ast-grep"])),
            Self::Lint => ("xtask", owned_cmd_args(&["lint"])),
            Self::Typos => ("xtask", owned_cmd_args(&["typos"])),
            Self::Similarity => (
                "xtask",
                owned_cmd_args(&["similarity", "--profile", "audit"]),
            ),
            Self::Orphans => (
                "xtask",
                owned_cmd_args(&["orphans", "--deny", "--audit-mode"]),
            ),
        };
        args.extend(scope.flags_for(self.scope_tool()));
        match self {
            Self::FmtCheck => args.push("--check".to_owned()),
            Self::Clippy => args.extend(owned_cmd_args(&["--all-targets", "--", "-D", "warnings"])),
            _ => {}
        }
        StageCommand { program, args }
    }

    #[must_use]
    pub const fn audit_name(self) -> &'static str {
        match self {
            Self::FmtCheck => "fmt-check",
            Self::Clippy => "clippy",
            Self::AstGrep => "ast-grep",
            Self::Lint => "lint",
            Self::Typos => "typos",
            Self::Similarity => "similarity",
            Self::Orphans => "orphans",
        }
    }

    #[must_use]
    pub const fn audit_section(self) -> &'static str {
        match self {
            Self::Lint => "xtask lint",
            _ => self.audit_name(),
        }
    }

    #[must_use]
    pub fn health_command(self) -> StageCommand {
        let args = match self {
            Self::FmtCheck => owned_cmd_args(&["xtask", "format", "--check"]),
            Self::Clippy => owned_cmd_args(&["xtask", "clippy"]),
            Self::AstGrep => owned_cmd_args(&["xtask", "ast-grep"]),
            Self::Lint => owned_cmd_args(&["xtask", "lint"]),
            Self::Typos => owned_cmd_args(&["xtask", "typos"]),
            Self::Similarity => owned_cmd_args(&["xtask", "similarity", "--profile=strict"]),
            Self::Orphans => owned_cmd_args(&["xtask", "orphans", "--deny"]),
        };
        StageCommand {
            args,
            program: "cargo",
        }
    }

    const fn scope_tool(self) -> Tool {
        match self {
            Self::FmtCheck => Tool::Fmt,
            Self::Clippy => Tool::Clippy,
            Self::AstGrep => Tool::AstGrep,
            Self::Lint => Tool::Xtask,
            Self::Typos => Tool::Typos,
            Self::Similarity => Tool::Similarity,
            Self::Orphans => Tool::Orphans,
        }
    }
}

#[derive(Debug)]
pub struct StageCommand {
    pub program: &'static str,
    pub args: Vec<String>,
}
