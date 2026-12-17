use anyhow::Result;
use kithara_devtools_ratchet::{exclude::attrs_are_test_only, violation::Violation};
use syn::{FnArg, Signature};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "fn_arg_count";
}

pub(crate) struct FnArgCount;

impl Check<crate::config::ArchConfig> for FnArgCount {
    fn caches_by_file(&self) -> bool {
        true
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.fn_arg_count;
        super::runner::run_parsed_files(ctx, |_path, rel, file, violations| {
            if attrs_are_test_only(&file.attrs) {
                return Ok(());
            }

            let hits = super::metrics::walk_fn_items(&file.items, true, |label, sig, _, out| {
                let n = count_args(sig);
                if n > 0 {
                    out.push((label, n));
                }
            });

            for (label, count) in hits {
                if count < cfg.warn {
                    continue;
                }
                let key = format!("{rel}::{label}");
                let msg = format!(
                    "{label}: {count} parameters (warn threshold {}); consider a value \
                     object or splitting responsibilities",
                    cfg.warn
                );
                violations.push(Violation::warn(consts::ID, key, msg));
            }
            Ok(())
        })
    }
}

fn count_args(sig: &Signature) -> usize {
    sig.inputs
        .iter()
        .filter(|i| !matches!(i, FnArg::Receiver(_)))
        .count()
}

#[cfg(test)]
mod tests {
    use super::count_args;

    #[test]
    fn argument_counts_follow_production_reachability() {
        let file = syn::parse_file(
            r#"
fn production(a: u8, b: u8) {}
#[cfg(all(
    test,
    feature = "fixtures",
))]
mod fixtures {
    fn helper(a: u8, b: u8, c: u8) {}
    mod nested { fn helper(a: u8) {} }
}
#[cfg(test)]
fn helper(a: u8) {}
#[cfg(all(test, feature = "fixtures"))]
impl Real { fn helper(&self, a: u8) {} }
impl Real {
    #[cfg(test)]
    fn helper(&self, a: u8) {}
    #[cfg(any(test, feature = "runtime"))]
    fn runtime(&self, a: u8, b: u8) {}
}
#[cfg(any(test, feature = "runtime"))]
fn runtime(a: u8) {}
#[cfg(not(test))]
fn production_branch(a: u8) {}
"#,
        )
        .expect("fixture parses");
        let counts =
            super::super::metrics::walk_fn_items(&file.items, true, |label, sig, _, out| {
                let n = count_args(sig);
                if n > 0 {
                    out.push((label, n));
                }
            });

        assert_eq!(
            counts,
            [
                ("production".to_string(), 2),
                ("Real::runtime".to_string(), 2),
                ("runtime".to_string(), 1),
                ("production_branch".to_string(), 1),
            ]
        );
    }
}
