use proc_macro2::{Span, TokenStream};
use syn::{
    Error, Expr, Ident, Token,
    parse::{Parse, ParseStream},
};

use crate::{
    PlatformEntry, PlatformSelector,
    platform::{parse_feature, parse_platform},
};

bitflags::bitflags! {
    /// Execution modes and explicit boolean settings of a test attribute.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct TestFlags: u16 {
        const BROWSER = 1 << 0;
        const LOOM = 1 << 1;
        const MIRI = 1 << 2;
        const MULTI_THREAD = 1 << 3;
        const NATIVE_ONLY = 1 << 4;
        const SELENIUM = 1 << 5;
        const SERIAL = 1 << 6;
        const TOKIO = 1 << 7;
        const WASM_ONLY = 1 << 8;
        const FLASH_EXPLICIT = 1 << 9;
        const FLASH_ENABLED = 1 << 10;
    }
}

/// Timeout specification parsed from `timeout(...)` in `#[kithara::test]`.
#[derive(Clone)]
#[non_exhaustive]
pub enum TestTimeout {
    /// Named `TestBudget` tier (`Quick`, `Long`, `Heavy`, or `Network`).
    Budget(Ident),
    /// Explicit duration expression kept during the workspace budget migration.
    Legacy(Expr),
}

impl TestTimeout {
    /// Returns the named budget identifier when a `TestBudget` tier was specified.
    #[must_use]
    pub fn budget(&self) -> Option<&Ident> {
        match self {
            Self::Budget(ident) => Some(ident),
            Self::Legacy(_) => None,
        }
    }

    /// Returns the legacy duration expression when an explicit duration was parsed.
    #[must_use]
    pub fn legacy(&self) -> Option<&Expr> {
        match self {
            Self::Budget(_) => None,
            Self::Legacy(expr) => Some(expr),
        }
    }
}

/// Arguments accepted by the shared Kithara test attribute.
#[derive(Clone, Default, fieldwork::Fieldwork)]
#[fieldwork(get, set)]
pub struct TestArgs {
    #[field(get(copy))]
    flags: TestFlags,
    hang_timeout_secs: Option<u64>,
    #[field(get(option_borrow_inner = false))]
    timeout: Option<TestTimeout>,
    tracing_filter: Option<String>,
    soft_fail_patterns: Vec<String>,
    /// The target variants emitted for each case unless that case overrides them.
    platform: Vec<PlatformEntry>,
    /// Cargo feature required for every case emitted by this function.
    feature: Option<syn::LitStr>,
    /// Ignore every emitted test where this `cfg` predicate holds.
    ignore: Option<(TokenStream, syn::LitStr)>,
}

impl TestArgs {
    fn check_exclusive(
        &self,
        a: TestFlags,
        a_name: &str,
        b: TestFlags,
        b_name: &str,
    ) -> syn::Result<()> {
        if self.flags.contains(a | b) {
            Err(Error::new(
                Span::call_site(),
                format!("`{a_name}` and `{b_name}` are mutually exclusive"),
            ))
        } else {
            Ok(())
        }
    }

    /// The explicit flash setting; absence keeps the expansion's default.
    #[must_use]
    pub fn flash(&self) -> Option<bool> {
        self.flags
            .contains(TestFlags::FLASH_EXPLICIT)
            .then_some(self.flags.contains(TestFlags::FLASH_ENABLED))
    }

    pub(crate) fn parse_budget(input: ParseStream<'_>) -> syn::Result<Ident> {
        let expected = "timeout requires a TestBudget tier name: Quick, Long, Heavy or Network";
        let budget: Ident = input.parse().map_err(|_| input.error(expected))?;
        if !input.is_empty()
            || !matches!(
                budget.to_string().as_str(),
                "Quick" | "Long" | "Heavy" | "Network"
            )
        {
            return Err(Error::new(budget.span(), expected));
        }
        Ok(budget)
    }

    fn parse_parameter(&mut self, ident: &Ident, input: ParseStream<'_>) -> syn::Result<()> {
        match ident.to_string().as_str() {
            "timeout" => {
                let content;
                syn::parenthesized!(content in input);
                self.set_timeout(Some(Self::parse_timeout(&content)?));
            }
            "flash" => {
                let content;
                syn::parenthesized!(content in input);
                let lit: syn::LitBool = content.parse()?;
                self.flags.insert(TestFlags::FLASH_EXPLICIT);
                self.flags.set(TestFlags::FLASH_ENABLED, lit.value);
            }
            "hang_timeout_secs" => {
                let content;
                syn::parenthesized!(content in input);
                let secs: syn::LitInt = content.parse()?;
                self.set_hang_timeout_secs(Some(secs.base10_parse()?));
            }
            "soft_fail" => {
                self.set_soft_fail_patterns(parse_soft_fail(input, ident)?);
            }
            "tracing" => {
                let content;
                syn::parenthesized!(content in input);
                let value: syn::LitStr = content.parse()?;
                self.set_tracing_filter(Some(value.value()));
            }
            "ignore" => {
                let content;
                syn::parenthesized!(content in input);
                let condition = crate::platform::cfg_predicate(&content.parse()?)?;
                content.parse::<Token![,]>()?;
                let reason: syn::LitStr = content.parse()?;
                if !content.is_empty() {
                    return Err(content
                        .error("unexpected tokens after `ignore(<predicate>, \"<reason>\")`"));
                }
                if self.ignore.is_some() {
                    return Err(Error::new(ident.span(), "ignore is repeated"));
                }
                self.ignore = Some((condition, reason));
            }
            other => {
                return Err(Error::new(
                    ident.span(),
                    format!("unknown argument: {other}"),
                ));
            }
        }
        Ok(())
    }

    fn parse_timeout(input: ParseStream<'_>) -> syn::Result<TestTimeout> {
        let fork = input.fork();
        if fork.parse::<Ident>().is_ok() && fork.is_empty() {
            return Self::parse_budget(input).map(TestTimeout::Budget);
        }
        let expr: Expr = input.parse()?;
        if !input.is_empty() {
            return Err(input.error("unexpected tokens after timeout expression"));
        }
        Ok(TestTimeout::Legacy(expr))
    }

    fn validate(&mut self) -> syn::Result<()> {
        self.validate_exclusive_modes()?;
        for platform in &self.platform {
            self.validate_platform(platform.selector)?;
        }

        if self.flags.contains(TestFlags::LOOM) && !self.soft_fail_patterns.is_empty() {
            return Err(Error::new(
                Span::call_site(),
                "`loom` and `soft_fail` are mutually exclusive",
            ));
        }

        if self.flags.contains(TestFlags::SELENIUM) {
            self.flags.insert(
                TestFlags::NATIVE_ONLY
                    | TestFlags::TOKIO
                    | TestFlags::SERIAL
                    | TestFlags::MULTI_THREAD,
            );
        }

        if self.flags.contains(TestFlags::LOOM) {
            self.flags.insert(TestFlags::NATIVE_ONLY);
        }

        if self.flags.contains(TestFlags::MULTI_THREAD) && !self.flags.contains(TestFlags::TOKIO) {
            return Err(Error::new(
                Span::call_site(),
                "`multi_thread` requires `tokio` (or `selenium` which implies it)",
            ));
        }

        Ok(())
    }

    fn validate_exclusive_modes(&self) -> syn::Result<()> {
        self.check_exclusive(TestFlags::TOKIO, "tokio", TestFlags::WASM_ONLY, "wasm")?;
        self.check_exclusive(
            TestFlags::WASM_ONLY,
            "wasm",
            TestFlags::NATIVE_ONLY,
            "native",
        )?;
        self.check_exclusive(TestFlags::BROWSER, "browser", TestFlags::WASM_ONLY, "wasm")?;
        self.check_exclusive(
            TestFlags::SELENIUM,
            "selenium",
            TestFlags::WASM_ONLY,
            "wasm",
        )?;
        self.check_exclusive(
            TestFlags::SELENIUM,
            "selenium",
            TestFlags::BROWSER,
            "browser",
        )?;
        self.check_exclusive(TestFlags::LOOM, "loom", TestFlags::WASM_ONLY, "wasm")?;
        self.check_exclusive(TestFlags::LOOM, "loom", TestFlags::BROWSER, "browser")?;
        self.check_exclusive(TestFlags::LOOM, "loom", TestFlags::SELENIUM, "selenium")?;
        self.check_exclusive(
            TestFlags::LOOM,
            "loom",
            TestFlags::MULTI_THREAD,
            "multi_thread",
        )?;
        self.check_exclusive(TestFlags::LOOM, "loom", TestFlags::TOKIO, "tokio")?;

        Ok(())
    }

    /// Concrete and all-platform declarations need a native entry.
    /// Defaults retain the configured target modes; exclusions can also gate WASM.
    ///
    /// # Errors
    ///
    /// Returns an error naming the conflicting mode.
    pub fn validate_platform(&self, platform: PlatformSelector) -> syn::Result<()> {
        if platform == PlatformSelector::Default {
            return Ok(());
        }
        let native_only = matches!(platform, PlatformSelector::All | PlatformSelector::Only(_));
        let browser_only = self.flags.contains(TestFlags::BROWSER)
            && !self
                .flags
                .intersects(TestFlags::TOKIO | TestFlags::NATIVE_ONLY);
        for (conflict, name) in [
            (
                native_only && self.flags.contains(TestFlags::WASM_ONLY),
                "wasm",
            ),
            (native_only && browser_only, "browser"),
            (self.flags.contains(TestFlags::LOOM), "loom"),
        ] {
            if conflict {
                return Err(Error::new(
                    Span::call_site(),
                    format!("`platform = {platform}` and `{name}` are mutually exclusive"),
                ));
            }
        }
        Ok(())
    }
}

impl Parse for TestArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self::default();
        while !input.is_empty() {
            let ident: Ident = input.parse()?;
            let name = ident.to_string();
            if let Some(flag) = mode_flag(&name) {
                args.flags.insert(flag);
            } else {
                match name.as_str() {
                    "platform" => {
                        if !args.platform.is_empty() {
                            return Err(Error::new(ident.span(), "platform is repeated"));
                        }
                        args.set_platform(parse_platform(input)?);
                    }
                    "feature" => {
                        if args.feature.is_some() {
                            return Err(Error::new(ident.span(), "feature is repeated"));
                        }
                        args.set_feature(Some(parse_feature(input)?));
                    }
                    _ => args.parse_parameter(&ident, input)?,
                }
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        args.validate()?;
        Ok(args)
    }
}

fn mode_flag(name: &str) -> Option<TestFlags> {
    match name {
        "tokio" => Some(TestFlags::TOKIO),
        "wasm" => Some(TestFlags::WASM_ONLY),
        "native" => Some(TestFlags::NATIVE_ONLY),
        "browser" => Some(TestFlags::BROWSER),
        "loom" => Some(TestFlags::LOOM),
        "miri" => Some(TestFlags::MIRI),
        "serial" => Some(TestFlags::SERIAL),
        "selenium" => Some(TestFlags::SELENIUM),
        "multi_thread" => Some(TestFlags::MULTI_THREAD),
        _ => None,
    }
}

/// Reads the parenthesized, non-empty pattern list after `soft_fail`.
fn parse_soft_fail(input: ParseStream<'_>, ident: &Ident) -> syn::Result<Vec<String>> {
    let content;
    syn::parenthesized!(content in input);
    let patterns = content
        .parse_terminated(<syn::LitStr as Parse>::parse, Token![,])?
        .into_iter()
        .map(|pattern| pattern.value())
        .collect::<Vec<String>>();
    if patterns.is_empty() {
        return Err(Error::new(
            ident.span(),
            "soft_fail requires at least one pattern string",
        ));
    }
    Ok(patterns)
}

#[cfg(test)]
mod tests {
    use super::{TestArgs, TestTimeout};

    #[test]
    fn timeout_accepts_every_named_tier_and_legacy_expressions() -> syn::Result<()> {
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
        }
        for legacy in ["Duration::from_secs(5)", "browser_timeout(5, 30)"] {
            let args = syn::parse_str::<TestArgs>(&format!("timeout({legacy})"))?;
            assert!(
                args.timeout()
                    .as_ref()
                    .and_then(TestTimeout::legacy)
                    .is_some(),
                "{legacy}"
            );
        }
        Ok(())
    }

    #[test]
    fn timeout_rejects_removed_and_unknown_tier_names() {
        for invalid in [
            "timeout(Short)",
            "timeout(Medium)",
            "timeout(Unknown)",
            "timeout(Long, Heavy)",
            "flash_timeout(Quick)",
        ] {
            assert!(syn::parse_str::<TestArgs>(invalid).is_err(), "{invalid}");
        }
    }
}
