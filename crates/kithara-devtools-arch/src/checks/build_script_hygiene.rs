use anyhow::{Context as _, Result};
use kithara_devtools_context::common::scope::packages_in_scope;
use kithara_devtools_ratchet::{ScanPolicy, violation::Violation, walker::relative_to};
use syn::{Item, Stmt, visit::Visit};

use super::{Check, Context};
use crate::config::ArchConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "build_script_hygiene";
}

pub(crate) struct BuildScriptHygiene;

impl Check<ArchConfig> for BuildScriptHygiene {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::Unfiltered
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.build_script_hygiene;
        if !cfg.require_rerun_directive && cfg.forbidden_inputs.is_empty() {
            return Ok(Vec::new());
        }
        let mut violations = Vec::new();
        for package in packages_in_scope(ctx.metadata, ctx.scope) {
            for target in package
                .targets
                .iter()
                .filter(|target| target.is_custom_build())
            {
                let path = target.src_path.as_std_path();
                let rel = relative_to(ctx.workspace_root, path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let source = ctx
                    .scan
                    .source(path)
                    .with_context(|| format!("read build script: {rel}"))?;
                for input in &cfg.forbidden_inputs {
                    if source.contains(input) {
                        violations.push(Violation::deny(
                            self.id(),
                            format!("{rel}:input:{input}"),
                            format!("build script contains forbidden input `{input}`"),
                        ));
                    }
                }
                if cfg.require_rerun_directive {
                    let file = syn::parse_file(&source)
                        .with_context(|| format!("parse build script: {rel}"))?;
                    let main = file.items.iter().find_map(|item| match item {
                        Item::Fn(function) if function.sig.ident == "main" => Some(function),
                        _ => None,
                    });
                    let problem = main.map_or(Some("has no main function"), |main| {
                        main_problem(&main.block.stmts)
                    });
                    if let Some(problem) = problem {
                        violations.push(Violation::deny(
                            self.id(),
                            format!("{rel}:rerun"),
                            problem,
                        ));
                    }
                }
            }
        }
        Ok(violations)
    }
}

fn main_problem(statements: &[Stmt]) -> Option<&'static str> {
    for statement in statements {
        if is_directive(statement) {
            return None;
        }
        let mut exit = Exit::default();
        exit.visit_stmt(statement);
        if exit.found {
            return Some("returns before printing a rerun-if directive");
        }
    }
    Some("prints no rerun-if directive")
}

fn is_directive(statement: &Stmt) -> bool {
    let Stmt::Macro(statement) = statement else {
        return false;
    };
    let path = &statement.mac.path;
    let prints = path.is_ident("println")
        || (path.segments.len() == 2
            && path.segments[0].ident == "std"
            && path.segments[1].ident == "println");
    prints
        && statement
            .mac
            .tokens
            .clone()
            .into_iter()
            .next()
            .is_some_and(|token| {
                syn::parse_str::<syn::LitStr>(&token.to_string()).is_ok_and(|value| {
                    let value = value.value();
                    [
                        "cargo:rerun-if-changed=",
                        "cargo::rerun-if-changed=",
                        "cargo:rerun-if-env-changed=",
                        "cargo::rerun-if-env-changed=",
                    ]
                    .iter()
                    .any(|prefix| value.starts_with(prefix))
                })
            })
}

#[derive(Default)]
struct Exit {
    found: bool,
}

impl<'ast> Visit<'ast> for Exit {
    fn visit_expr_return(&mut self, _: &'ast syn::ExprReturn) {
        self.found = true;
    }

    fn visit_expr_try(&mut self, _: &'ast syn::ExprTry) {
        self.found = true;
    }

    fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}

    fn visit_item(&mut self, _: &'ast Item) {}
}

#[cfg(test)]
mod tests {
    use kithara_devtools_context::common::scope::Scope;

    use super::{BuildScriptHygiene, main_problem};
    use crate::{
        config::ArchConfig,
        testing::{run_check, workspace},
    };

    #[test]
    fn empty_hygiene_is_neutral_and_configured_hygiene_checks_declared_build_targets() {
        let (_directory, metadata) = workspace();
        let mut config = ArchConfig::default();
        assert!(run_check(&BuildScriptHygiene, &config, &metadata, Scope::default()).is_empty());
        config
            .thresholds
            .build_script_hygiene
            .require_rerun_directive = true;
        config.thresholds.build_script_hygiene.forbidden_inputs = vec!["REVISION_ID".into()];
        let findings = run_check(&BuildScriptHygiene, &config, &metadata, Scope::default());
        assert_eq!(findings.len(), 2);
        assert!(
            findings
                .iter()
                .all(|finding| finding.key.starts_with("client/build.rs:"))
        );
        let scope = Scope::new(vec!["bridge".into()], Vec::new());
        assert!(run_check(&BuildScriptHygiene, &config, &metadata, scope).is_empty());
    }

    #[test]
    fn rerun_directives_precede_early_exits_but_not_nested_returns() {
        for (body, valid) in [
            ("std::println!(\"cargo::rerun-if-changed=build.rs\");", true),
            (
                "println!(\"cargo:rerun-if-changed=build.rs\"); return;",
                true,
            ),
            ("println!(\"cargo::rerun-if-env-changed=SDK\");", true),
            (
                "if ready() { return; } println!(\"cargo:rerun-if-changed=build.rs\");",
                false,
            ),
            (
                "probe()?; println!(\"cargo:rerun-if-changed=build.rs\");",
                false,
            ),
            (
                "let _closure = || { return; }; println!(\"cargo:rerun-if-changed=build.rs\");",
                true,
            ),
            (
                "fn nested() { return; } println!(\"cargo:rerun-if-changed=build.rs\");",
                true,
            ),
            ("println!(\"cargo:not-a-rerun=path\");", false),
        ] {
            let block =
                syn::parse_str::<syn::Block>(&format!("{{ {body} }}")).expect("build script block");
            assert_eq!(main_problem(&block.stmts).is_none(), valid, "{body}");
        }
    }
}
