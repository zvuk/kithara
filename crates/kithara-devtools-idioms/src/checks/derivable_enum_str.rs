use std::fs;

use anyhow::Result;
use kithara_devtools_ratchet::violation::{Severity, Violation};

use super::{Check, Context, derivable_support::macro_vocabulary};

pub(crate) struct DerivableEnumStr;

impl Check<crate::config::IdiomsConfig> for DerivableEnumStr {
    fn id(&self) -> &'static str {
        "derivable_enum_str"
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let config = &ctx.config.thresholds.derivable_enum_str;
        if !config.enabled {
            return Ok(Vec::new());
        }
        ctx.scan.check_rust_files(ctx.scope, |path, relative, out| {
            let source = fs::read_to_string(path)?;
            let relative = relative.to_string_lossy();
            for (name, line) in check_source(&source) {
                let key = format!("{relative}:{line}:0");
                let message =
                    format!("enum vocabulary macro {name}: use #[derive(kithara_derive::EnumStr)]");
                out.push(Severity::from(config.severity).violation(self.id(), key, message));
            }
            Ok(())
        })
    }
}

fn check_source(source: &str) -> Vec<(String, usize)> {
    macro_vocabulary(source, |tokens| {
        tokens.contains("const")
            && tokens.contains("fn")
            && tokens.contains("match")
            && tokens.contains("stringify")
    })
}

#[cfg(test)]
mod tests {
    use super::check_source;

    #[test]
    fn reports_parallel_names_and_match() {
        assert_eq!(check_source("macro_rules! names { ($($v:ident),*) => { impl Value { const ALL: &'static [&'static str] = &[$(stringify!($v)),*]; fn name(&self) -> &'static str { match self { $(Self::$v => stringify!($v)),* } } } } }").len(), 1);
    }

    #[test]
    fn ignores_a_semantic_match_macro() {
        assert!(
            check_source("macro_rules! map { ($v:expr) => { match $v { 0 => 1, _ => 2 } } }")
                .is_empty()
        );
    }

    #[test]
    fn reports_a_macro_in_a_test_module() {
        assert_eq!(check_source("#[cfg(test)] mod tests { macro_rules! names { ($($v:ident),*) => { impl Value { const ALL: &'static [&'static str] = &[$(stringify!($v)),*]; fn name(&self) -> &'static str { match self { $(Self::$v => stringify!($v)),* } } } } } }").len(), 1);
    }
}
