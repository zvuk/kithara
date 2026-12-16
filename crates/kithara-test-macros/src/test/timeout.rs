use kithara_test_args::TestArgs;
use syn::{Expr, Ident, parse_quote};

pub(crate) fn resolve(args: &TestArgs) -> Expr {
    let budget = args
        .timeout()
        .clone()
        .unwrap_or_else(|| parse_quote!(Quick));
    resolve_budget(&budget)
}

/// Deadline for a named tier on every clock.
///
/// `TestBudget::timeout(true)` stays the one-second flash allowance.
/// `time::timeout` arms its duration on the test's own clock, so under flash
/// that allowance is one virtual second and fails every longer scenario.
/// The tier's real allowance is the deadline instead.
fn resolve_budget(budget: &Ident) -> Expr {
    parse_quote!(::kithara_test_utils::TestBudget::#budget.timeout(false))
}

#[cfg(test)]
mod tests {
    use kithara_test_args::TestArgs;
    use quote::ToTokens;

    use super::resolve;

    #[test]
    fn timeout_accepts_every_named_tier() -> syn::Result<()> {
        for tier in ["Quick", "Long", "Heavy", "Network"] {
            let args = syn::parse_str::<TestArgs>(&format!("timeout({tier})"))?;
            assert_eq!(
                args.timeout().as_ref().map(ToString::to_string).as_deref(),
                Some(tier)
            );
            let resolved = resolve(&args).to_token_stream().to_string();
            assert!(
                resolved.contains(&format!("TestBudget :: {tier} . timeout (false)")),
                "{tier}: {resolved}"
            );
            assert!(
                !resolved.contains("timeout (true)"),
                "{tier} must not collapse to the one-second flash allowance: {resolved}"
            );
            assert!(
                !resolved.contains("timeout_for_clock"),
                "{tier}: {resolved}"
            );
        }
        Ok(())
    }

    #[test]
    fn timeout_rejects_expressions_with_the_named_tier_diagnostic() {
        for expression in [
            "Short",
            "Medium",
            "SOME_TIMEOUT",
            "Long, Heavy",
            "Duration::from_secs(5)",
            "::std::time::Duration::from_millis(92270)",
            "browser_timeout(5, 30)",
            "if cfg!(miri) { Long } else { Quick }",
            "TestBudget::Long",
            "1",
        ] {
            let error = syn::parse_str::<TestArgs>(&format!("timeout({expression})"))
                .err()
                .expect("non-tier timeout must fail during macro argument parsing");
            assert_eq!(
                error.to_string(),
                "timeout requires a TestBudget tier name: Quick, Long, Heavy or Network",
                "{expression}"
            );
        }
        assert!(syn::parse_str::<TestArgs>("flash_timeout(Quick)").is_err());
    }

    #[test]
    fn a_missing_timeout_uses_quick() -> syn::Result<()> {
        let implicit = syn::parse_str::<TestArgs>("")?;
        let explicit = syn::parse_str::<TestArgs>("timeout(Quick)")?;
        assert_eq!(
            resolve(&implicit).to_token_stream().to_string(),
            resolve(&explicit).to_token_stream().to_string()
        );
        Ok(())
    }

    #[test]
    fn flash_keeps_the_real_tier_budget() -> syn::Result<()> {
        let real = syn::parse_str::<TestArgs>("flash(false), timeout(Heavy)")?;
        let flash = syn::parse_str::<TestArgs>("timeout(Heavy)")?;
        let real = resolve(&real).to_token_stream().to_string();
        let flash = resolve(&flash).to_token_stream().to_string();
        assert_eq!(real, flash);
        assert!(real.contains("TestBudget :: Heavy . timeout (false)"));
        assert!(!real.contains("timeout (true)"));
        Ok(())
    }
}
