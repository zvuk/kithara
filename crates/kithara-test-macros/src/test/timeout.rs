use kithara_test_args::TestArgs;
use syn::{Expr, Ident, parse_quote};

pub(crate) fn resolve(args: &TestArgs) -> Option<Expr> {
    let timeout = args.timeout().as_ref()?;
    let flash = args.flash().unwrap_or(true);
    timeout
        .budget()
        .map(|budget| resolve_budget(budget, flash))
        .or_else(|| timeout.legacy().cloned())
}

pub(crate) fn resolve_budget(budget: &Ident, flash: bool) -> Expr {
    parse_quote!({
        const __TIMEOUT: ::std::time::Duration =
            ::kithara_test_utils::TestBudget::#budget.timeout(false);
        ::kithara_test_utils::test::timeout_for_clock(
            __TIMEOUT,
            ::kithara_test_utils::TestBudget::#budget.timeout(true),
            #flash,
        )
    })
}

#[cfg(test)]
mod tests {
    use kithara_test_args::{TestArgs, TestTimeout};
    use quote::ToTokens;

    use super::resolve;

    #[test]
    fn timeout_accepts_every_named_tier() -> syn::Result<()> {
        for tier in ["Quick", "Long", "Heavy", "Network"] {
            let args = syn::parse_str::<TestArgs>(&format!("timeout({tier})"))?;
            assert_eq!(
                args.timeout()
                    .as_ref()
                    .and_then(TestTimeout::budget)
                    .map(ToString::to_string)
                    .as_deref(),
                Some(tier)
            );
            let resolved = resolve(&args)
                .expect("named tier resolves")
                .to_token_stream()
                .to_string();
            assert!(resolved.contains("const __TIMEOUT"), "{tier}: {resolved}");
            assert!(
                resolved.contains(&format!("TestBudget :: {tier} . timeout (false)")),
                "{tier}: {resolved}"
            );
            assert!(
                resolved.contains(&format!("TestBudget :: {tier} . timeout (true)")),
                "{tier}: {resolved}"
            );
            assert!(resolved.contains("timeout_for_clock"), "{tier}: {resolved}");
        }
        Ok(())
    }

    #[test]
    fn timeout_rejects_invalid_tier_names_and_keeps_legacy_during_cutover() -> syn::Result<()> {
        for expression in ["Short", "Medium", "SOME_TIMEOUT", "Long, Heavy"] {
            assert!(
                syn::parse_str::<TestArgs>(&format!("timeout({expression})")).is_err(),
                "timeout expression must be rejected: {expression}"
            );
        }
        assert!(syn::parse_str::<TestArgs>("flash_timeout(Quick)").is_err());

        let legacy = syn::parse_str::<TestArgs>("timeout(Duration::from_secs(5))")?;
        assert!(
            legacy
                .timeout()
                .as_ref()
                .and_then(TestTimeout::legacy)
                .is_some()
        );
        let resolved = resolve(&legacy)
            .expect("legacy timeout resolves")
            .to_token_stream()
            .to_string();
        assert_eq!(resolved, "Duration :: from_secs (5)");
        Ok(())
    }

    #[test]
    fn a_missing_timeout_returns_none_during_cutover() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("")?;
        assert!(resolve(&args).is_none());
        Ok(())
    }

    #[test]
    fn clock_mode_selects_the_matching_budget() -> syn::Result<()> {
        let real = syn::parse_str::<TestArgs>("flash(false), timeout(Heavy)")?;
        let flash = syn::parse_str::<TestArgs>("timeout(Heavy)")?;
        let real = resolve(&real)
            .expect("real budget")
            .to_token_stream()
            .to_string();
        let flash = resolve(&flash)
            .expect("flash budget")
            .to_token_stream()
            .to_string();
        assert!(real.contains("TestBudget :: Heavy . timeout (false)"));
        assert!(real.contains("TestBudget :: Heavy . timeout (true)"));
        assert!(real.contains("timeout_for_clock"));
        assert_ne!(real, flash);
        Ok(())
    }
}
