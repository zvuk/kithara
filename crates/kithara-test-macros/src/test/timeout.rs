use kithara_test_args::TestArgs;
use syn::{Expr, parse_quote};

/// The scenario deadline: constant under Flash, configurable on the real clock.
pub(crate) fn resolve(args: &TestArgs) -> Expr {
    let budget = args
        .timeout()
        .clone()
        .unwrap_or_else(|| parse_quote!(Quick));
    let flash = args.flash().unwrap_or(true);
    parse_quote!(::kithara_test_utils::test::timeout_for_clock(
        ::kithara_test_utils::TestBudget::#budget.wall_timeout(false),
        ::kithara_test_utils::TestBudget::#budget.timeout(false),
        #flash,
    ))
}

/// The real time a test can take: the tier's allowance on the real clock,
/// the cached Flash allowance for every tier.
pub(crate) fn resolve_wall(args: &TestArgs) -> Expr {
    let budget = args
        .timeout()
        .clone()
        .unwrap_or_else(|| parse_quote!(Quick));
    let flash = args.flash().unwrap_or(true);
    parse_quote!({
        ::kithara_test_utils::test::timeout_for_clock(
            ::kithara_test_utils::TestBudget::#budget.wall_timeout(false),
            ::kithara_test_utils::TestBudget::#budget.wall_timeout(true),
            #flash,
        )
    })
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
                resolved.contains("wall_timeout (false)"),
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
    fn flash_wall_time_uses_the_cached_budget_for_every_tier() -> syn::Result<()> {
        for tier in ["Quick", "Long", "Heavy", "Network"] {
            let args = syn::parse_str::<TestArgs>(&format!("timeout({tier})"))?;
            let wall = resolve_wall(&args).to_token_stream().to_string();
            assert!(
                wall.contains(&format!(
                    "timeout_for_clock (:: kithara_test_utils :: TestBudget :: {tier} . wall_timeout (false) , :: kithara_test_utils :: TestBudget :: {tier} . wall_timeout (true) , true ,)"
                )),
                "{tier} must use the runtime Flash wall budget: {wall}"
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
                    "timeout_for_clock (:: kithara_test_utils :: TestBudget :: {tier} . wall_timeout (false) , :: kithara_test_utils :: TestBudget :: {tier} . wall_timeout (true) , false ,)"
                )),
                "{tier} must spend its own allowance of real time: {wall}"
            );
            let scenario = resolve(&real).to_token_stream().to_string();
            assert!(
                scenario.contains(&format!("TestBudget :: {tier} . wall_timeout (false)")),
                "{tier}: real scenario deadlines must honor the tier override: {scenario}"
            );
        }
        Ok(())
    }
}
