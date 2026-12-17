use kithara_test_args::TestArgs;
use syn::{Expr, Ident, parse_quote};

/// The scenario deadline: the tier's allowance on the test's own clock.
pub(crate) fn resolve(args: &TestArgs) -> Expr {
    let budget = args
        .timeout()
        .clone()
        .unwrap_or_else(|| parse_quote!(Quick));
    resolve_budget(&budget)
}

/// The real time a test may take: the tier's allowance on the real clock,
/// one second under Flash for every tier.
pub(crate) fn resolve_wall(args: &TestArgs) -> Expr {
    let budget = args
        .timeout()
        .clone()
        .unwrap_or_else(|| parse_quote!(Quick));
    let flash = args.flash().unwrap_or(true);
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

/// `time::timeout` arms its duration on the test's own clock, so the tier's
/// allowance bounds the scenario in virtual seconds under Flash just as it
/// does in real seconds on the real clock. Real time is bounded separately
/// by [`resolve_wall`].
fn resolve_budget(budget: &Ident) -> Expr {
    parse_quote!(::kithara_test_utils::TestBudget::#budget.timeout(false))
}

#[cfg(test)]
mod tests {
    use kithara_test_args::TestArgs;
    use quote::ToTokens;

    use super::{resolve, resolve_wall};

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
        assert_eq!(
            resolve_wall(&implicit).to_token_stream().to_string(),
            resolve_wall(&explicit).to_token_stream().to_string()
        );
        Ok(())
    }

    #[test]
    fn flash_wall_time_is_one_second_whatever_the_tier() -> syn::Result<()> {
        for tier in ["Quick", "Long", "Heavy", "Network"] {
            let args = syn::parse_str::<TestArgs>(&format!("timeout({tier})"))?;
            let wall = resolve_wall(&args).to_token_stream().to_string();
            assert!(
                wall.contains(&format!(
                    "timeout_for_clock (__TIMEOUT , :: kithara_test_utils :: TestBudget :: {tier} . timeout (true) , true ,)"
                )),
                "{tier} must spend one second of wall time under Flash: {wall}"
            );
        }
        Ok(())
    }

    #[test]
    fn real_clock_wall_time_is_the_tier_allowance() -> syn::Result<()> {
        for tier in ["Quick", "Long", "Heavy", "Network"] {
            let real = syn::parse_str::<TestArgs>(&format!("flash(false), timeout({tier})"))?;
            let wall = resolve_wall(&real).to_token_stream().to_string();
            assert!(
                wall.contains(&format!(
                    "timeout_for_clock (__TIMEOUT , :: kithara_test_utils :: TestBudget :: {tier} . timeout (true) , false ,)"
                )),
                "{tier} must spend its own allowance of real time: {wall}"
            );
            let flash = syn::parse_str::<TestArgs>(&format!("timeout({tier})"))?;
            assert_eq!(
                resolve(&real).to_token_stream().to_string(),
                resolve(&flash).to_token_stream().to_string(),
                "{tier}: the scenario deadline does not depend on the clock"
            );
        }
        Ok(())
    }
}
