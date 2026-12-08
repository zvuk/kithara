use std::collections::BTreeSet;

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
        let packages = packages_in_scope(ctx.metadata, ctx.scope);
        let forbidden_inputs: BTreeSet<_> =
            cfg.forbidden_inputs.iter().map(String::as_str).collect();
        let mut violations = Vec::new();
        for package in ctx.metadata.workspace_packages() {
            for target in package
                .targets
                .iter()
                .filter(|target| target.is_custom_build())
            {
                let path = target.src_path.as_std_path();
                let rel = relative_to(ctx.workspace_root, path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if !packages.iter().any(|selected| selected.id == package.id)
                    && !ctx.scope.key_in_scope(&rel)
                {
                    continue;
                }
                let source = ctx
                    .scan
                    .source(path)
                    .with_context(|| format!("read build script: {rel}"))?;
                for &input in &forbidden_inputs {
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
                    if let Some(problem) = rerun_problem(&file) {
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

fn rerun_problem(file: &syn::File) -> Option<&'static str> {
    let mut mains = file.items.iter().filter_map(|item| match item {
        Item::Fn(function) if function.sig.ident == "main" => Some(function),
        _ => None,
    });
    let Some(first) = mains.next() else {
        return Some("has no main function");
    };
    std::iter::once(first)
        .chain(mains)
        .find_map(|main| main_problem(&main.block.stmts))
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
    let (attributes, invocation) = match statement {
        Stmt::Macro(statement) => (statement.attrs.as_slice(), &statement.mac),
        Stmt::Expr(syn::Expr::Macro(expression), None) => {
            (expression.attrs.as_slice(), &expression.mac)
        }
        _ => return false,
    };
    if attributes
        .iter()
        .any(|attribute| attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr"))
    {
        return false;
    }
    let path = &invocation.path;
    let prints = path.is_ident("println")
        || (path.segments.len() == 2
            && path.segments[0].ident == "std"
            && path.segments[1].ident == "println");
    prints
        && invocation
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
    use std::fs;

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
    fn path_scopes_keep_build_script_findings() {
        let (_directory, metadata) = workspace();
        let mut config = ArchConfig::default();
        config
            .thresholds
            .build_script_hygiene
            .require_rerun_directive = true;
        config.thresholds.build_script_hygiene.forbidden_inputs = vec!["REVISION_ID".into()];
        for path in ["client/build.rs", "client"] {
            let scope = Scope::new(Vec::new(), vec![path.into()]);
            let findings = run_check(&BuildScriptHygiene, &config, &metadata, scope);
            let keys: Vec<_> = findings.into_iter().map(|finding| finding.key).collect();
            assert_eq!(
                keys,
                ["client/build.rs:input:REVISION_ID", "client/build.rs:rerun"],
                "{path}"
            );
        }
        for path in ["bridge", "client/src/lib.rs"] {
            let scope = Scope::new(Vec::new(), vec![path.into()]);
            assert!(
                run_check(&BuildScriptHygiene, &config, &metadata, scope).is_empty(),
                "{path}"
            );
        }
    }

    #[test]
    fn rerun_directives_precede_early_exits_but_not_nested_returns() {
        for (body, valid) in [
            ("println!(\"cargo::rerun-if-changed=build.rs\")", true),
            (
                "#[cfg(any())] println!(\"cargo::rerun-if-changed=build.rs\");",
                false,
            ),
            (
                "#[cfg_attr(all(), cfg(any()))] println!(\"cargo::rerun-if-changed=build.rs\");",
                false,
            ),
            (
                "#[cfg(any())] println!(\"cargo::rerun-if-changed=build.rs\")",
                false,
            ),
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

    #[test]
    fn duplicate_forbidden_inputs_have_one_diagnostic_key() {
        let (_directory, metadata) = workspace();
        let mut config = ArchConfig::default();
        config.thresholds.build_script_hygiene.forbidden_inputs =
            vec!["REVISION_ID".into(), "REVISION_ID".into()];
        let findings = run_check(&BuildScriptHygiene, &config, &metadata, Scope::default());
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].key, "client/build.rs:input:REVISION_ID");
    }

    #[test]
    fn every_conditional_main_requires_an_unconditional_rerun_directive() {
        let (directory, metadata) = workspace();
        let mut config = ArchConfig::default();
        config
            .thresholds
            .build_script_hygiene
            .require_rerun_directive = true;
        for (source, valid) in [
            (
                r#"#[cfg(unix)] fn main() { println!("cargo::rerun-if-changed=build.rs") }
#[cfg(not(unix))] fn main() {}"#,
                false,
            ),
            (
                r#"#[cfg(unix)] fn main() {}
#[cfg(not(unix))] fn main() { println!("cargo::rerun-if-changed=build.rs") }"#,
                false,
            ),
            (
                r#"#[cfg(unix)] fn main() { println!("cargo::rerun-if-changed=build.rs") }
#[cfg(not(unix))] fn main() { println!("cargo:rerun-if-env-changed=SDK"); }"#,
                true,
            ),
            (
                r#"#[cfg(unix)] fn main() {}
#[cfg(not(unix))] fn main() {}"#,
                false,
            ),
        ] {
            fs::write(directory.path().join("client/build.rs"), source).expect("conditional mains");
            let findings = run_check(&BuildScriptHygiene, &config, &metadata, Scope::default());
            assert_eq!(findings.is_empty(), valid, "{source}");
            if !valid {
                assert_eq!(findings.len(), 1);
                assert_eq!(findings[0].key, "client/build.rs:rerun");
            }
        }
    }
}
