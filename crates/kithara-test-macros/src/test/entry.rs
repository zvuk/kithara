#![allow(
    clippy::needless_pass_by_value,
    reason = "proc_macro parse_macro_input! produces owned values"
)]

use kithara_test_args::{
    PlatformEntry, PlatformSelector, TestArgs, TestFlags, TestPlatform, default_platforms,
};
use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{Attribute, Error, Expr, Ident, ItemFn, ReturnType, parse_macro_input, parse_quote};

use super::{
    case::{case_ident, extract_cases, is_case_attr},
    expand_async::emit_browser_test,
    expand_sync::{emit_native_only_one, emit_one_test},
    fixture_args::{ParamInfo, extract_params, make_preamble},
    shared::{
        finalize_body, make_ambient_stmt, make_dedicated_worker_config, make_serial_attr,
        make_test_setup, make_wasm_serial_guard, wrap_with_sync_participation, wrap_with_timeout,
    },
};

/// Unified async/wasm test attribute.
///
/// Flags (`tokio`, `wasm`, `native`, `browser`, `loom`, `timeout`, `ignore`,
/// `env`, `tracing`, `soft_fail`, `serial`, `multi_thread`, `selenium`) can be
/// combined and support `#[case]` parameterization plus fixture injection.
/// Native `#[by_ref]` fixtures are owned outside the async poll and borrowed by the body.
pub(crate) fn expand(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as TestArgs);
    let func = parse_macro_input!(item as ItemFn);

    match generate(args, func) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn generate(args: TestArgs, func: ItemFn) -> syn::Result<TokenStream2> {
    if args.flags().contains(TestFlags::LOOM) && func.sig.asyncness.is_some() {
        return Err(Error::new_spanned(
            func.sig.asyncness,
            "`loom` requires a synchronous deterministic model; extract the concurrent contract \
             from async integration work",
        ));
    }
    if args.flags().contains(TestFlags::LOOM) && !matches!(func.sig.output, ReturnType::Default) {
        return Err(Error::new_spanned(
            &func.sig.output,
            "`loom` tests must return `()` so every failing permutation panics inside the model",
        ));
    }

    let cases = extract_cases(&func.attrs)?;
    let mut attributes: Vec<_> = func
        .attrs
        .iter()
        .filter(|a| !is_case_attr(a))
        .cloned()
        .collect();
    if let Some((condition, reason)) = args.ignore() {
        let ignore: syn::Meta = parse_quote!(cfg_attr(#condition, ignore = #reason));
        attributes.push(parse_quote!(#[#ignore]));
    }
    if let Some(feature) = args.feature() {
        attributes.push(parse_quote!(#[cfg(feature = #feature)]));
    }
    if let Some(condition) = args.cfg() {
        attributes.push(parse_quote!(#[cfg(#condition)]));
    }
    let params = extract_params(&func)?;

    // The emit paths enter dynamic flash after installing ambient. Ordinary
    // platform time calls then use the same mode in the body and its callees.

    let mut tests = TokenStream2::new();
    let variant = Variant {
        func: &func,
        params: &params,
    };
    if cases.is_empty() {
        for (platform, default_guard) in platform_variants(&args, args.platform())? {
            let mut attributes = attributes.clone();
            attributes.extend(default_guard);
            let name = resolve_platform(&func.sig.ident, platform, &mut attributes)?;
            tests.extend(variant.emit(&args, attributes, &name, None, false));
        }
    } else {
        for case in &cases {
            let mut case_args = args.clone();
            if let Some(budget) = case.args.timeout() {
                case_args.set_timeout(Some(budget.clone()));
            }
            let platforms = if case.args.platform().is_empty() {
                args.platform()
            } else {
                case.args.platform()
            };
            for (platform, default_guard) in platform_variants(&case_args, platforms)? {
                let mut case_attributes = attributes.clone();
                case_attributes.extend(default_guard);
                let base_name = resolve_platform(&func.sig.ident, platform, &mut case_attributes)?;
                case_attributes.extend(case.attributes());
                let name = case_ident(&base_name, case);
                tests.extend(variant.emit(
                    &case_args,
                    case_attributes,
                    &name,
                    Some(case.args.values()),
                    case.args.miri(),
                ));
            }
        }
    }
    Ok(tests)
}

type PlatformVariant = (Option<PlatformSelector>, Option<Attribute>);

fn platform_variants(
    args: &TestArgs,
    platforms: &[PlatformEntry],
) -> syn::Result<Vec<PlatformVariant>> {
    for platform in platforms {
        args.validate_platform(platform.selector)?;
    }
    let implicit = [PlatformEntry {
        selector: PlatformSelector::Default,
        feature: None,
    }];
    let selectors = if platforms.is_empty() {
        &implicit[..]
    } else {
        platforms
    };
    let mut variants: Vec<PlatformVariant> = Vec::new();
    for selector in selectors {
        if selector.selector != PlatformSelector::Default {
            let guard = selector
                .feature
                .as_ref()
                .map(|feature| parse_quote!(#[cfg(feature = #feature)]));
            variants.push((Some(selector.selector), guard));
            continue;
        }
        let exclusions: Vec<TokenStream2> = selectors
            .iter()
            .filter(|entry| entry.selector != PlatformSelector::Default)
            .map(|entry| {
                let condition = platform_cfg(entry.selector);
                match &entry.feature {
                    Some(feature) => quote!(all(#condition, feature = #feature)),
                    None => condition,
                }
            })
            .collect();
        let guard: Option<Attribute> =
            (!exclusions.is_empty()).then(|| parse_quote!(#[cfg(not(any(#(#exclusions),*)))]));
        let defaults = default_platforms()?;
        if defaults.is_empty() {
            variants.push((None, guard));
        } else {
            variants.extend(
                defaults
                    .iter()
                    .map(|selector| (Some(*selector), guard.clone())),
            );
        }
    }
    Ok(variants)
}

fn resolve_platform(
    fn_name: &Ident,
    platform: Option<PlatformSelector>,
    attributes: &mut Vec<Attribute>,
) -> syn::Result<Ident> {
    let Some(platform) = platform else {
        return Ok(fn_name.clone());
    };
    let selector = platform;
    let (platform, excluded) = match selector {
        PlatformSelector::Default => {
            return Err(Error::new(fn_name.span(), "default cannot refer to itself"));
        }
        PlatformSelector::All => {
            return Ok(format_ident!("{}{}", PlatformSelector::ALL_PREFIX, fn_name));
        }
        PlatformSelector::Only(platform) => (platform, false),
        PlatformSelector::Not(platform) => (platform, true),
    };
    let condition = platform_cfg(selector);
    attributes.push(parse_quote!(#[cfg(#condition)]));
    let prefix = if excluded { "platform_not" } else { "platform" };
    Ok(format_ident!(
        "{}_{}_{}",
        prefix,
        platform.name(),
        fn_name,
        span = fn_name.span()
    ))
}

struct Variant<'a> {
    func: &'a ItemFn,
    params: &'a [ParamInfo],
}

impl Variant<'_> {
    fn emit(
        &self,
        args: &TestArgs,
        mut attributes: Vec<Attribute>,
        name: &Ident,
        case_values: Option<&[Expr]>,
        miri: bool,
    ) -> TokenStream2 {
        if !miri && !args.flags().contains(TestFlags::MIRI) {
            attributes.push(parse_quote!(#[cfg_attr(miri, ignore = "not selected for Miri")]));
        }
        let remaining_attrs: Vec<_> = attributes.iter().collect();
        let ctx = GenCtx {
            args,
            params: self.params,
            remaining_attrs: &remaining_attrs,
            case_values,
            is_async: self.func.sig.asyncness.is_some(),
            vis: &self.func.vis,
            fn_name: name,
            ret_type: &self.func.sig.output,
            body_stmts: &self.func.block.stmts,
        };
        generate_branch(&ctx)
    }
}

fn platform_cfg(selector: PlatformSelector) -> TokenStream2 {
    let platform = match selector {
        PlatformSelector::Only(platform) | PlatformSelector::Not(platform) => platform,
        PlatformSelector::All | PlatformSelector::Default => return quote!(all()),
    };
    let condition = match platform {
        TestPlatform::Apple => quote! { any(target_os = "macos", target_os = "ios") },
        TestPlatform::Ios | TestPlatform::Android | TestPlatform::Linux | TestPlatform::Windows => {
            let target_os = platform.name();
            quote! { target_os = #target_os }
        }
    };
    if matches!(selector, PlatformSelector::Not(_)) {
        quote!(not(#condition))
    } else {
        condition
    }
}

fn generate_branch(ctx: &GenCtx<'_>) -> TokenStream2 {
    let flags = ctx.args.flags();
    if flags.contains(TestFlags::WASM_ONLY) {
        return generate_wasm_only(ctx);
    }
    if flags.contains(TestFlags::NATIVE_ONLY) && !flags.contains(TestFlags::BROWSER) {
        return generate_native_only(ctx);
    }
    if flags.contains(TestFlags::BROWSER) {
        return generate_browser(ctx);
    }
    generate_default(ctx)
}

pub(crate) struct GenCtx<'a> {
    pub(crate) fn_name: &'a Ident,
    pub(crate) ret_type: &'a ReturnType,
    pub(crate) args: &'a TestArgs,
    pub(crate) vis: &'a syn::Visibility,
    pub(crate) remaining_attrs: &'a [&'a Attribute],
    pub(crate) case_values: Option<&'a [Expr]>,
    pub(crate) params: &'a [ParamInfo],
    pub(crate) body_stmts: &'a [syn::Stmt],
    pub(crate) is_async: bool,
}

fn generate_wasm_only(ctx: &GenCtx<'_>) -> TokenStream2 {
    let name = ctx.fn_name;
    let preamble = make_preamble(ctx.params, ctx.case_values);
    let scoped = preamble.scoped(false);
    let preamble = &preamble.body;
    let test_setup = make_test_setup(ctx.args, ctx.remaining_attrs);
    // wasm emission: no per-poll `with_ambient`, the body-held scope is
    // the sole ambient writer - KEEP it.
    let ambient = make_ambient_stmt(ctx.args);
    let body_stmts = ctx.body_stmts;
    let full = quote! { { #test_setup #scoped #preamble #ambient #(#body_stmts)* } };
    let with_timeout = wrap_with_timeout(&full, ctx.args, true, name, ctx.ret_type);
    let wrapped = finalize_body(&with_timeout, ctx.args, name, true, false);
    let serial_guard = make_wasm_serial_guard(ctx.args);
    let remaining_attrs = ctx.remaining_attrs;
    let worker_config = make_dedicated_worker_config(remaining_attrs);
    let vis = ctx.vis;
    let ret_type = ctx.ret_type;
    quote! {
        #worker_config
        #(#remaining_attrs)*
        #[cfg(target_arch = "wasm32")]
        #[wasm_bindgen_test::wasm_bindgen_test]
        #vis async fn #name() #ret_type {
            #serial_guard
            #wrapped
        }
    }
}

fn generate_native_only(ctx: &GenCtx<'_>) -> TokenStream2 {
    let native_is_async = ctx.is_async || ctx.args.flags().contains(TestFlags::TOKIO);
    let serial_attr = make_serial_attr(ctx.args);
    let name = emitted_name(ctx.fn_name, ctx.args);
    let preamble = make_preamble(ctx.params, ctx.case_values);
    let scoped = preamble.scoped(false);
    let test_setup = make_test_setup(ctx.args, ctx.remaining_attrs);
    let ambient = make_ambient_stmt(ctx.args);
    let body_stmts = ctx.body_stmts;
    // Plain body for the async-native branches (sole ambient holder there
    // is the per-poll `with_ambient`); held body for the sync branch.
    let full_plain = preamble.with_body(body_stmts);
    let preamble = &preamble.body;
    let sync_body = wrap_with_sync_participation(&quote! { #(#body_stmts)* }, ctx.args);
    let full_held = quote! { #test_setup #scoped #preamble #ambient #sync_body };
    emit_native_only_one(
        ctx,
        &name,
        &full_plain,
        &full_held,
        &serial_attr,
        native_is_async,
    )
}

fn emitted_name(name: &Ident, args: &TestArgs) -> Ident {
    if args.flags().contains(TestFlags::LOOM) {
        format_ident!("loom_model_{name}", span = name.span())
    } else {
        name.clone()
    }
}

/// browser: WASM with `tokio::ensure_thread_pool` init, optionally dual-platform.
///   browser alone -> wasm-only + init
///   native, browser -> sync native + browser wasm
///   tokio, browser -> async native + browser wasm
fn generate_browser(ctx: &GenCtx<'_>) -> TokenStream2 {
    let browser_only = !ctx.args.flags().contains(TestFlags::TOKIO)
        && !ctx.args.flags().contains(TestFlags::NATIVE_ONLY);
    let preamble = make_preamble(ctx.params, ctx.case_values);
    emit_browser_test(
        ctx.fn_name,
        ctx.vis,
        ctx.ret_type,
        ctx.remaining_attrs,
        ctx.is_async,
        &preamble,
        ctx.body_stmts,
        ctx.args,
        browser_only,
    )
}

fn generate_default(ctx: &GenCtx<'_>) -> TokenStream2 {
    let preamble = make_preamble(ctx.params, ctx.case_values);
    emit_one_test(
        ctx.fn_name,
        ctx.vis,
        ctx.ret_type,
        ctx.remaining_attrs,
        ctx.is_async,
        &preamble,
        ctx.body_stmts,
        ctx.args,
    )
}

#[cfg(test)]
mod tests {
    use syn::{
        Expr, Lit, Meta, Token,
        punctuated::Punctuated,
        visit_mut::{self, VisitMut},
    };

    use super::{TestArgs, emitted_name, generate};

    #[test]
    fn unmarked_tests_are_visible_but_ignored_under_miri() -> syn::Result<()> {
        for attrs in ["", "tokio", "native", "wasm", "browser", "loom", "serial"] {
            let args = syn::parse_str::<TestArgs>(attrs)?;
            let function = syn::parse_str("fn contract() {}")?;
            let expanded = generate(args, function)?.to_string();
            assert!(
                expanded.contains("cfg_attr (miri , ignore = \"not selected for Miri\")"),
                "{attrs}: {expanded}"
            );
        }
        Ok(())
    }

    #[test]
    fn marked_tests_keep_their_native_expansion() -> syn::Result<()> {
        for attrs in ["", "tokio", "native", "serial"] {
            let source = "fn contract() {}";
            let original = generate(syn::parse_str(attrs)?, syn::parse_str(source)?)?
                .to_string()
                .replace(
                    "# [cfg_attr (miri , ignore = \"not selected for Miri\")] ",
                    "",
                );
            let marked = generate(
                syn::parse_str(&format!("miri, {attrs}"))?,
                syn::parse_str(source)?,
            )?
            .to_string();
            assert_eq!(marked, original, "{attrs}");
        }
        Ok(())
    }

    #[derive(Default)]
    struct FixtureContext {
        async_depth: usize,
        calls: Vec<bool>,
    }

    impl VisitMut for FixtureContext {
        fn visit_expr_async_mut(&mut self, expression: &mut syn::ExprAsync) {
            self.async_depth += 1;
            visit_mut::visit_expr_async_mut(self, expression);
            self.async_depth -= 1;
        }

        fn visit_expr_call_mut(&mut self, expression: &mut syn::ExprCall) {
            if let Expr::Path(path) = &*expression.func
                && path.path.is_ident("owner")
            {
                self.calls.push(self.async_depth > 0);
            }
            visit_mut::visit_expr_call_mut(self, expression);
        }

        fn visit_item_fn_mut(&mut self, item: &mut syn::ItemFn) {
            let depth = usize::from(item.sig.asyncness.is_some());
            self.async_depth += depth;
            visit_mut::visit_item_fn_mut(self, item);
            self.async_depth -= depth;
        }
    }

    #[test]
    fn borrowed_native_fixture_is_created_outside_async_poll() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, native")?;
        let function = syn::parse_str("async fn contract(#[by_ref] owner: &Owner) {}")?;
        let mut expanded = syn::parse2::<syn::File>(generate(args, function)?)?;
        let mut context = FixtureContext::default();
        context.visit_file_mut(&mut expanded);

        assert_eq!(context.calls, [false]);
        Ok(())
    }

    #[test]
    fn borrowed_timeout_fixture_is_created_outside_async_poll() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, native, timeout(Quick)")?;
        let function = syn::parse_str("async fn contract(#[by_ref] owner: &Owner) {}")?;
        let mut expanded = syn::parse2::<syn::File>(generate(args, function)?)?;
        let mut context = FixtureContext::default();
        context.visit_file_mut(&mut expanded);

        assert_eq!(context.calls, [false]);
        Ok(())
    }

    #[test]
    fn ordinary_fixture_stays_inside_async_poll() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, native")?;
        let function = syn::parse_str("async fn contract(owner: Owner) {}")?;
        let mut expanded = syn::parse2::<syn::File>(generate(args, function)?)?;
        let mut context = FixtureContext::default();
        context.visit_file_mut(&mut expanded);

        assert_eq!(context.calls, [true]);
        Ok(())
    }

    #[test]
    fn borrowed_fixture_accepts_raw_parameter_names() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, native")?;
        let function = syn::parse_str("async fn contract(#[by_ref] r#type: &Owner) {}")?;
        syn::parse2::<syn::File>(generate(args, function)?)?;
        Ok(())
    }

    #[test]
    fn borrowed_fixture_is_local_to_each_emitted_target() -> syn::Result<()> {
        for (attrs, source, expected) in [
            (
                "native",
                "fn contract(#[by_ref] owner: &Owner) {}",
                vec![false],
            ),
            (
                "wasm",
                "async fn contract(#[by_ref] owner: &Owner) {}",
                vec![true],
            ),
            (
                "tokio, browser",
                "async fn contract(#[by_ref] owner: &Owner) {}",
                vec![true, false],
            ),
            (
                "",
                "async fn contract(#[by_ref] owner: &Owner) {}",
                vec![false, true],
            ),
        ] {
            let args = syn::parse_str::<TestArgs>(attrs)?;
            let function = syn::parse_str(source)?;
            let mut expanded = syn::parse2::<syn::File>(generate(args, function)?)?;
            let mut context = FixtureContext::default();
            context.visit_file_mut(&mut expanded);

            assert_eq!(context.calls, expected, "{attrs}");
        }
        Ok(())
    }

    #[test]
    fn borrowed_fixture_rejects_other_parameter_sources() -> syn::Result<()> {
        for source in [
            "async fn contract(#[by_ref] owner: Owner) {}",
            "async fn contract(#[by_ref] owner: &mut Owner) {}",
            "async fn contract(#[case] #[by_ref] owner: &Owner) {}",
            "async fn contract(#[future] #[by_ref] owner: &Owner) {}",
            "async fn contract(#[future(awt)] #[by_ref] owner: &Owner) {}",
        ] {
            let args = syn::parse_str::<TestArgs>("native")?;
            let function = syn::parse_str(source)?;
            assert!(generate(args, function).is_err(), "accepted `{source}`");
        }
        Ok(())
    }

    #[test]
    fn loom_tests_have_a_filterable_name() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("loom")?;
        let name = syn::parse_str("concurrent_contract")?;

        assert_eq!(emitted_name(&name, &args), "loom_model_concurrent_contract");
        Ok(())
    }

    fn emitted_tests(attrs: &str, source: &str) -> syn::Result<Vec<(String, bool)>> {
        let expanded = generate(syn::parse_str(attrs)?, syn::parse_str(source)?)?;
        let file = syn::parse2::<syn::File>(expanded)?;
        Ok(file
            .items
            .iter()
            .filter_map(|item| match item {
                syn::Item::Fn(function) => Some((
                    function.sig.ident.to_string(),
                    function.attrs.iter().any(|attr| {
                        quote::quote!(#attr).to_string()
                            == "# [cfg (any (target_os = \"macos\" , target_os = \"ios\"))]"
                    }),
                )),
                _ => None,
            })
            .collect())
    }

    #[test]
    fn declared_case_is_apple_only_and_carries_the_platform_segment() -> syn::Result<()> {
        let source = "#[case::portable(1)]\n#[case::native(platform = apple, 2)]\n\
                      #[case(platform = apple, 3)]\nfn contract(value: u8) {}";
        for attrs in ["native", "tokio, native"] {
            let tests = emitted_tests(attrs, source)?;
            assert_eq!(
                tests,
                [
                    ("contract_portable".to_owned(), false),
                    ("platform_apple_contract_native".to_owned(), true),
                    ("platform_apple_contract_case_3".to_owned(), true),
                ],
                "{attrs}"
            );
        }
        Ok(())
    }

    #[test]
    fn declared_case_of_a_dual_target_test_keeps_only_its_native_entry() -> syn::Result<()> {
        let source = "#[case::portable(1)]\n#[case::native(platform = apple, 2)]\n\
                      async fn contract(value: u8) {}";
        let tests = emitted_tests("tokio, browser", source)?;
        assert!(
            tests
                .iter()
                .filter(|(name, _)| name.starts_with("platform_apple_"))
                .all(|(_, apple)| *apple),
            "{tests:?}"
        );
        assert!(
            tests
                .iter()
                .any(|(name, apple)| name == "contract_portable" && !apple),
            "{tests:?}"
        );
        Ok(())
    }

    #[test]
    fn declared_test_applies_its_platform_to_every_case() -> syn::Result<()> {
        assert_eq!(
            emitted_tests("native, platform = apple", "fn contract() {}")?,
            [("platform_apple_contract".to_owned(), true)]
        );
        assert_eq!(
            emitted_tests(
                "native, platform = apple",
                "#[case(1)]\n#[case(2)]\nfn contract(value: u8) {}"
            )?,
            [
                ("platform_apple_contract_case_1".to_owned(), true),
                ("platform_apple_contract_case_2".to_owned(), true),
            ]
        );
        Ok(())
    }

    #[test]
    fn declared_platform_sets_the_target_os_and_name() -> syn::Result<()> {
        for (platform, condition) in [
            ("apple", r#"any (target_os = "macos" , target_os = "ios")"#),
            ("ios", r#"target_os = "ios""#),
            ("android", r#"target_os = "android""#),
            ("linux", r#"target_os = "linux""#),
            ("windows", r#"target_os = "windows""#),
        ] {
            let tests = emitted_test_sources(
                &format!("native, platform = {platform}"),
                "fn contract() {}",
            )?;
            let [(name, source)] = &tests[..] else {
                panic!("expected one test for {platform}: {tests:?}");
            };
            assert_eq!(name, &format!("platform_{platform}_contract"));
            assert!(
                source.contains(&format!("# [cfg ({condition})]")),
                "{source}"
            );
        }
        Ok(())
    }

    #[test]
    fn default_platform_is_identical_to_an_omitted_platform() -> syn::Result<()> {
        for attrs in ["", "tokio", "native", "wasm", "browser", "loom"] {
            let function = "fn contract() {}";
            let implicit = generate(syn::parse_str(attrs)?, syn::parse_str(function)?)?;
            let explicit = generate(
                syn::parse_str(&format!("platform = default, {attrs}"))?,
                syn::parse_str(function)?,
            )?;
            assert_eq!(explicit.to_string(), implicit.to_string(), "{attrs}");
        }
        Ok(())
    }

    #[test]
    fn explicit_case_default_resets_the_function_platform() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "native, platform = apple",
            "#[case::inherited(1)] #[case::portable(platform = default, 2)] fn contract(#[case] value: u8) {}",
        )?;
        assert_eq!(tests[0].0, "platform_apple_contract_inherited");
        assert_eq!(tests[1].0, "contract_portable");
        assert!(restricts_target(&tests[0].1));
        assert!(!restricts_target(&tests[1].1));
        Ok(())
    }

    #[test]
    fn default_and_android_share_inputs_with_one_case_per_target() -> syn::Result<()> {
        for attrs in [
            "native, platform = [default, android]",
            "native, platform = [android, default]",
        ] {
            let expanded = generate(
                syn::parse_str(attrs)?,
                syn::parse_str(
                    "#[case::short(16)] #[case::regular(1000)] fn contract(#[case] frames: u32) {}",
                )?,
            )?;
            let file = syn::parse2::<syn::File>(expanded)?;
            for os in [
                "macos", "ios", "linux", "windows", "android", "freebsd", "wasm32",
            ] {
                let mut selected = Vec::<String>::new();
                for item in &file.items {
                    let syn::Item::Fn(function) = item else {
                        continue;
                    };
                    let mut enabled = true;
                    for attr in function
                        .attrs
                        .iter()
                        .filter(|attr| attr.path().is_ident("cfg"))
                    {
                        enabled &= test_cfg_matches(&attr.parse_args()?, os, &[])?;
                    }
                    if enabled {
                        selected.push(function.sig.ident.to_string());
                    }
                }
                let expected = match os {
                    "android" => vec![
                        "platform_android_contract_short",
                        "platform_android_contract_regular",
                    ],
                    "wasm32" => Vec::new(),
                    _ => vec!["contract_short", "contract_regular"],
                };
                assert_eq!(selected, expected, "{attrs}, target {os}");
            }
        }
        Ok(())
    }

    fn test_cfg_matches(meta: &Meta, os: &str, features: &[&str]) -> syn::Result<bool> {
        match meta {
            Meta::NameValue(value) => {
                let Expr::Lit(expression) = &value.value else {
                    panic!("unexpected cfg value")
                };
                let Lit::Str(value_string) = &expression.lit else {
                    panic!("unexpected cfg literal")
                };
                if value.path.is_ident("feature") {
                    return Ok(features.iter().any(|name| *name == value_string.value()));
                }
                let target = if value.path.is_ident("target_os") {
                    os
                } else if value.path.is_ident("target_arch") {
                    if os == "wasm32" { "wasm32" } else { "aarch64" }
                } else {
                    panic!("unexpected cfg key")
                };
                Ok(value_string.value() == target)
            }
            Meta::List(list) => {
                let children =
                    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
                if list.path.is_ident("not") {
                    assert_eq!(children.len(), 1);
                    return Ok(!test_cfg_matches(
                        children.first().expect("one cfg child"),
                        os,
                        features,
                    )?);
                }
                let all = list.path.is_ident("all");
                assert!(all || list.path.is_ident("any"));
                for child in children {
                    let value = test_cfg_matches(&child, os, features)?;
                    if value != all {
                        return Ok(value);
                    }
                }
                Ok(all)
            }
            Meta::Path(_) => panic!("unexpected cfg predicate"),
        }
    }

    #[test]
    fn feature_qualified_android_preserves_the_portable_fallback() -> syn::Result<()> {
        let expanded = generate(
            syn::parse_str("native, platform = [default, android(feature = \"client-host\")]")?,
            syn::parse_str(
                "#[case::not_found(404)] #[case::retryable(500)] fn contract(#[case] status: u16) {}",
            )?,
        )?;
        let file = syn::parse2::<syn::File>(expanded)?;
        for os in ["macos", "ios", "linux", "windows", "android"] {
            for enabled_feature in [false, true] {
                let features = if enabled_feature {
                    &["client-host"][..]
                } else {
                    &[][..]
                };
                let mut selected = Vec::<String>::new();
                for item in &file.items {
                    let syn::Item::Fn(function) = item else {
                        continue;
                    };
                    let mut enabled = true;
                    for attr in function
                        .attrs
                        .iter()
                        .filter(|attr| attr.path().is_ident("cfg"))
                    {
                        enabled &= test_cfg_matches(&attr.parse_args()?, os, features)?;
                    }
                    if enabled {
                        selected.push(function.sig.ident.to_string());
                    }
                }
                let prefix = if os == "android" && enabled_feature {
                    "platform_android_"
                } else {
                    ""
                };
                assert_eq!(
                    selected,
                    [
                        format!("{prefix}contract_not_found"),
                        format!("{prefix}contract_retryable")
                    ],
                    "{os}, feature={enabled_feature}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn function_and_case_feature_guards_intersect_without_changing_flash_mode() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "native, feature = \"flash\"",
            "#[case(feature = \"client-host\", 1)] fn contract(#[case] value: u8) {}",
        )?;
        assert_eq!(tests.len(), 1);
        assert!(tests[0].1.contains("cfg (feature = \"flash\")"));
        assert!(tests[0].1.contains("cfg (feature = \"client-host\")"));
        let tests = emitted_test_sources("native, flash(true)", "fn contract() {}")?;
        assert!(!tests[0].1.contains("cfg (feature = \"flash\")"));
        Ok(())
    }

    #[test]
    fn worker_configuration_requires_an_enabled_wasm_case() -> syn::Result<()> {
        for mode in ["wasm", "browser", "native, browser", "tokio, browser"] {
            let file = syn::parse2::<syn::File>(generate(
                syn::parse_str(&format!("{mode}, feature = \"extra\""))?,
                syn::parse_str(
                    "#[case::first(feature = \"first\", 1)] \
                     #[case::second(feature = \"second\", 2)] \
                     fn contract(#[case] value: u8) {}",
                )?,
            )?)?;
            for features in [
                &[][..],
                &["first", "second"][..],
                &["extra"][..],
                &["extra", "first"][..],
                &["extra", "second"][..],
                &["extra", "first", "second"][..],
            ] {
                let mut enabled = 0;
                for item in &file.items {
                    let syn::Item::Const(config) = item else {
                        continue;
                    };
                    let mut included = true;
                    for attr in config
                        .attrs
                        .iter()
                        .filter(|attr| attr.path().is_ident("cfg"))
                    {
                        included &= test_cfg_matches(&attr.parse_args()?, "wasm32", features)?;
                    }
                    enabled += usize::from(included);
                }
                let expected = if features.contains(&"extra") {
                    usize::from(features.contains(&"first"))
                        + usize::from(features.contains(&"second"))
                } else {
                    0
                };
                assert_eq!(enabled, expected, "{mode}, {features:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn repeated_function_platforms_are_rejected_before_mode_validation() {
        for args in [
            "platform = android, platform = apple",
            "platform = default, platform = android",
            "wasm, platform = all, platform = default",
        ] {
            let error = syn::parse_str::<TestArgs>(args)
                .err()
                .expect("repeated platform");
            assert!(
                error.to_string().contains("platform is repeated"),
                "{args}: {error}"
            );
        }
    }

    #[test]
    fn platform_lists_expand_shared_cases_without_a_platform_case_axis() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "native, platform = [linux, android]",
            "#[case::short(16)] #[case::regular(1000)] fn contract(#[case] frames: u32) {}",
        )?;
        let names: Vec<_> = tests.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "platform_linux_contract_short",
                "platform_android_contract_short",
                "platform_linux_contract_regular",
                "platform_android_contract_regular",
            ]
        );
        assert!(tests[0].1.contains(r#"# [cfg (target_os = "linux")]"#));
        assert!(tests[1].1.contains(r#"# [cfg (target_os = "android")]"#));
        Ok(())
    }

    #[test]
    fn case_budgets_apply_to_every_platform_variant() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "native, platform = [apple, android], timeout(Long)",
            "#[case::inherited(1)] #[case::overridden(2; timeout(Heavy))] fn contract(#[case] value: u8) {}",
        )?;
        assert_eq!(tests.len(), 4);
        for (name, budget) in [
            ("platform_apple_contract_inherited", "Long"),
            ("platform_android_contract_inherited", "Long"),
            ("platform_apple_contract_overridden", "Heavy"),
            ("platform_android_contract_overridden", "Heavy"),
        ] {
            let (_, source) = tests.iter().find(|(test, _)| test == name).expect(name);
            assert!(
                source.contains(&format!("TestBudget :: {budget} . wall_timeout")),
                "{name}: {source}"
            );
        }
        Ok(())
    }

    #[test]
    fn all_platforms_emit_each_case_once_without_restricting_the_target() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "native, platform = all",
            "#[case::short(16)] #[case::regular(1000)] fn contract(#[case] frames: u32) {}",
        )?;
        let names: Vec<_> = tests.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "platform_all_contract_short",
                "platform_all_contract_regular"
            ]
        );
        assert!(tests.iter().all(|(_, source)| !restricts_target(source)));
        let tests = emitted_test_sources(
            "native",
            "#[case(platform = all, 16)] fn contract(#[case] frames: u32) {}",
        )?;
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].0, "platform_all_contract_case_1");
        Ok(())
    }

    #[test]
    fn case_platform_list_overrides_the_function_selection() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "native, platform = android",
            "#[case::host(platform = not(android), 1)] #[case::os(platform = [linux, android], 2)] fn contract(#[case] value: u8) {}",
        )?;
        let names: Vec<_> = tests.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "platform_not_android_contract_host",
                "platform_linux_contract_os",
                "platform_android_contract_os"
            ]
        );
        assert!(
            tests[0]
                .1
                .contains(r#"# [cfg (not (target_os = "android"))]"#)
        );
        Ok(())
    }

    #[test]
    fn platform_lists_reject_empty_duplicate_and_malformed_selectors() {
        for value in [
            "[]",
            "[android, android]",
            "[all, android]",
            "[default, default]",
            "[default, all]",
            "[apple, ios]",
            "[not(android), linux]",
            "[not(android), not(ios)]",
            "not()",
            "not(android, ios)",
            "[android, not(unknown_os)]",
            "android(feature = \"\")",
            "android(other = \"client-host\")",
            "default(feature = \"flash\")",
        ] {
            assert!(
                syn::parse_str::<TestArgs>(&format!("platform = {value}")).is_err(),
                "{value}"
            );
            assert!(
                syn::parse_str::<kithara_test_args::CaseArgs>(&format!("platform = {value}"))
                    .is_err(),
                "{value}"
            );
        }
        for value in ["feature = \"\"", "feature = \"flash\", feature = \"flash\""] {
            assert!(syn::parse_str::<TestArgs>(value).is_err(), "{value}");
            assert!(
                syn::parse_str::<kithara_test_args::CaseArgs>(value).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn named_case_overrides_the_function_platform() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "native, platform = apple",
            "#[case::inherited(1)]\n#[case::overridden(platform = ios, 2)]\nfn contract(#[case] value: u8) {}",
        )?;
        let [(inherited, apple), (overridden, ios)] = &tests[..] else {
            panic!("expected two cases: {tests:?}");
        };
        assert_eq!(inherited, "platform_apple_contract_inherited");
        assert_eq!(overridden, "platform_ios_contract_overridden");
        assert!(apple.contains(r#"# [cfg (any (target_os = "macos" , target_os = "ios"))]"#));
        assert!(ios.contains(r#"# [cfg (target_os = "ios")]"#));
        assert!(!ios.contains(r#"target_os = "macos""#));
        Ok(())
    }

    #[test]
    fn unknown_platform_diagnostic_lists_supported_values() -> syn::Result<()> {
        let function_error = syn::parse_str::<TestArgs>("platform = unknown_os")
            .err()
            .expect("unknown function platform must fail");
        let case_error = generate(
            syn::parse_str("native")?,
            syn::parse_str("#[case(platform = unknown_os, 1)] fn contract(#[case] value: u8) {}")?,
        )
        .expect_err("unknown case platform must fail");

        for error in [function_error, case_error] {
            let message = error.to_string();
            assert!(
                message.contains("unknown platform `unknown_os`"),
                "{message}"
            );
            assert!(
                message.contains("apple, ios, android, linux, windows"),
                "{message}"
            );
        }
        Ok(())
    }

    #[test]
    fn platform_rejects_non_native_modes() -> syn::Result<()> {
        for attrs in [
            "platform = apple, wasm",
            "browser, platform = apple",
            "loom, platform = apple",
            "wasm, platform = all",
            "browser, platform = all",
        ] {
            assert!(
                syn::parse_str::<TestArgs>(attrs).is_err(),
                "accepted {attrs}"
            );
        }
        for (attrs, source) in [
            (
                "wasm",
                "#[case(platform = apple, 1)]\nasync fn contract(value: u8) {}",
            ),
            (
                "loom",
                "#[case(platform = apple, 1)]\nfn contract(value: u8) {}",
            ),
        ] {
            assert!(
                generate(syn::parse_str(attrs)?, syn::parse_str(source)?).is_err(),
                "accepted `{attrs}` `{source}`"
            );
        }
        Ok(())
    }

    #[test]
    fn loom_rejects_async_and_non_unit_tests() -> syn::Result<()> {
        for source in [
            "async fn contract() {}",
            "fn contract() -> Result<(), String> { Ok(()) }",
        ] {
            let args = syn::parse_str::<TestArgs>("loom")?;
            let function = syn::parse_str(source)?;

            assert!(generate(args, function).is_err(), "accepted `{source}`");
        }
        Ok(())
    }

    #[test]
    fn serial_browser_guard_precedes_body_timeout() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("browser, serial, timeout(Long)")?;
        let function = syn::parse_str("async fn stress() {}")?;

        let expanded = generate(args, function)?.to_string();
        let guard = expanded.find("wasm_serial_guard").expect("serial guard");
        let timeout = expanded.find("time :: timeout").expect("body timeout");

        assert!(guard < timeout, "serial wait consumed the body timeout");
        Ok(())
    }

    #[test]
    fn serial_sync_wasm_test_becomes_async() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("serial")?;
        let function = syn::parse_str("fn contract() {}")?;

        let expanded = generate(args, function)?.to_string();

        assert!(expanded.contains("async fn contract"));
        assert!(expanded.contains("wasm_serial_guard"));
        Ok(())
    }

    #[test]
    fn every_entry_uses_quick_when_timeout_is_omitted() -> syn::Result<()> {
        for (attrs, source) in [
            ("", "fn contract() {}"),
            ("serial", "fn contract() {}"),
            ("", "async fn contract() {}"),
            ("tokio", "async fn contract() {}"),
            ("native", "fn contract() {}"),
            ("native, tokio", "async fn contract() {}"),
            ("browser", "async fn contract() {}"),
            ("native, browser", "fn contract() {}"),
            ("tokio, browser", "async fn contract() {}"),
            ("wasm", "async fn contract() {}"),
            ("loom", "fn contract() {}"),
            ("flash(false)", "fn contract() {}"),
            ("", "#[case::default(1)] fn contract(#[case] value: u8) {}"),
        ] {
            let expanded = generate(syn::parse_str(attrs)?, syn::parse_str(source)?)?;
            let file = syn::parse2::<syn::File>(expanded)?;
            assert!(!file.items.is_empty(), "{attrs}: no entries emitted");
            for item in &file.items {
                let syn::Item::Fn(function) = item else {
                    continue;
                };
                let body = &function.block;
                let body = quote::quote!(#body).to_string();
                assert!(body.contains("TestBudget :: Quick"), "{attrs}: {body}");
                assert!(body.contains("record_test_hang"), "{attrs}: {body}");
            }
        }
        Ok(())
    }

    #[test]
    fn every_emitted_test_starts_its_load_once() -> syn::Result<()> {
        for (attrs, source) in [
            ("", "fn contract() {}"),
            ("", "async fn contract() {}"),
            ("tokio", "async fn contract() {}"),
            ("tokio, timeout(Long)", "async fn contract() {}"),
            ("tokio, native", "async fn contract() {}"),
            ("tokio, native, timeout(Long)", "async fn contract() {}"),
            ("browser", "async fn contract() {}"),
        ] {
            let args = syn::parse_str::<TestArgs>(attrs)?;
            let function = syn::parse_str(source)?;

            let expanded = generate(args, function)?.to_string();
            assert_eq!(
                expanded.matches("LoadGuard").count(),
                expanded.matches("fn contract").count(),
                "`{attrs}` `{source}` must start the load once per emitted test: {expanded}"
            );
        }
        Ok(())
    }

    #[test]
    fn should_panic_test_suppresses_panic_dumps() -> syn::Result<()> {
        for source in [
            "#[should_panic]\nfn contract() {}",
            "#[should_panic(expected = \"boom\")]\nasync fn contract() {}",
        ] {
            let args = syn::parse_str::<TestArgs>("")?;
            let function = syn::parse_str(source)?;

            let expanded = generate(args, function)?.to_string();
            assert!(
                expanded.contains("suppress_expected_panic_dumps"),
                "`{source}` must suppress panic dumps"
            );
        }
        Ok(())
    }

    #[test]
    fn ordinary_test_keeps_panic_dumps_armed() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("")?;
        let function = syn::parse_str("fn contract() {}")?;

        let expanded = generate(args, function)?.to_string();

        assert!(!expanded.contains("suppress_expected_panic_dumps"));
        Ok(())
    }

    #[test]
    fn synchronous_native_entries_participate_after_installing_ambient() -> syn::Result<()> {
        for attrs in [
            "",
            "native",
            "serial",
            "native, browser",
            "native, timeout(Long)",
        ] {
            let args = syn::parse_str::<TestArgs>(attrs)?;
            let function = syn::parse_str("fn contract() -> Result<(), String> { Ok(()) }")?;
            let expanded = generate(args, function)?;
            let file = syn::parse2::<syn::File>(expanded)?;
            let native = file
                .items
                .iter()
                .find_map(|item| match item {
                    syn::Item::Fn(function) if function.sig.asyncness.is_none() => Some(function),
                    _ => None,
                })
                .expect("synchronous native entry");
            let expanded = quote::quote!(#native).to_string();
            assert_eq!(expanded.matches("participate_sync").count(), 1, "{attrs}");
            let ambient = expanded.find("ambient_scope").expect("ambient mode");
            let participation = expanded.find("participate_sync").expect("driver ownership");
            assert!(ambient < participation, "{attrs}");
        }
        Ok(())
    }

    #[test]
    fn async_wasm_loom_and_manual_clock_entries_keep_their_owner() -> syn::Result<()> {
        for (attrs, source) in [
            ("tokio, native", "async fn contract() {}"),
            ("", "async fn contract() {}"),
            ("wasm", "fn contract() {}"),
            ("browser", "async fn contract() {}"),
            ("loom", "fn contract() {}"),
            ("flash(false)", "fn contract() {}"),
            ("native, flash(false)", "fn contract() {}"),
            ("native, browser, flash(false)", "fn contract() {}"),
        ] {
            let args = syn::parse_str::<TestArgs>(attrs)?;
            let function = syn::parse_str(source)?;
            let expanded = generate(args, function)?.to_string();
            assert!(
                !expanded.contains("participate_sync"),
                "{attrs}: {expanded}"
            );
        }
        Ok(())
    }

    fn emitted_test_sources(attrs: &str, source: &str) -> syn::Result<Vec<(String, String)>> {
        let expanded = generate(syn::parse_str(attrs)?, syn::parse_str(source)?)?;
        Ok(syn::parse2::<syn::File>(expanded)?
            .items
            .into_iter()
            .filter_map(|item| match item {
                syn::Item::Fn(function) => Some((
                    function.sig.ident.to_string(),
                    quote::quote!(#function).to_string(),
                )),
                _ => None,
            })
            .collect())
    }

    fn restricts_target(source: &str) -> bool {
        let function = syn::parse_str::<syn::ItemFn>(source).expect("emitted function");
        function
            .attrs
            .iter()
            .any(|attr| quote::quote!(#attr).to_string().contains("target_os"))
    }

    #[test]
    fn test_cfg_gates_every_emitted_case() -> syn::Result<()> {
        for mode in [
            "",
            "native",
            "tokio",
            "wasm",
            "browser",
            "native, browser",
            "platform = [apple, windows]",
        ] {
            for predicate in ["unix", "windows", "all(not(miri), feature = \"x\")"] {
                let args = if mode.is_empty() {
                    format!("cfg({predicate})")
                } else {
                    format!("{mode}, cfg({predicate})")
                };
                let tests = emitted_test_sources(
                    &args,
                    "#[case::one(1)] #[case::two(2; cfg(not(miri)))] fn contract(#[case] value: u8) {}",
                )?;
                assert!(tests.len() >= 2, "{args}");
                let expected: syn::Meta = syn::parse_str(predicate)?;
                let expected = quote::quote!(#expected).to_string();
                for (_, source) in tests {
                    assert!(
                        source.contains(&format!("# [cfg ({expected})]")),
                        "{args}: {source}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn native_cfg_options_preserve_bare_gate_expansion() -> syn::Result<()> {
        for mode in ["native", "tokio", "wasm", "browser", "native, browser"] {
            for source in [
                "fn contract() {}",
                "#[case::one(1)] #[case::two(2)] fn contract(#[case] value: u8) {}",
            ] {
                let bare = generate(
                    syn::parse_str(mode)?,
                    syn::parse_str(&format!("#[cfg(all(unix, feature = \"x\"))] {source}"))?,
                )?;
                let native = generate(
                    syn::parse_str(&format!("{mode}, cfg(all(unix, feature = \"x\"))"))?,
                    syn::parse_str(source)?,
                )?;
                assert_eq!(bare.to_string(), native.to_string(), "{mode}: {source}");
            }
        }
        Ok(())
    }

    #[test]
    fn test_cfg_rejects_invalid_and_repeated_predicates() {
        for args in [
            "cfg(not())",
            "cfg(not(unix, windows))",
            "cfg(unix), cfg(windows)",
            "cfg(unix, windows)",
            "cfg(maybe(unix))",
        ] {
            assert!(syn::parse_str::<TestArgs>(args).is_err(), "{args}");
        }
    }

    #[test]
    fn case_options_apply_only_to_their_own_case() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "tokio, native, timeout(Quick)",
            r#"
        #[case::short(1)]
        #[case::long(2; timeout(Heavy), ignore(not(flash), "real-clock run on demand"))]
        #[case::apple(3; cfg(apple), miri)]
        async fn contract(#[case] value: u8) {}
        "#,
        )?;
        let [(short_name, short), (long_name, long), (apple_name, apple)] = &tests[..] else {
            panic!("one test per case: {tests:?}");
        };
        assert_eq!(
            [short_name, long_name, apple_name],
            ["contract_short", "contract_long", "contract_apple"]
        );

        assert!(short.contains("TestBudget :: Quick . timeout"), "{short}");
        assert!(!short.contains("ignore = \"real-clock"), "{short}");
        assert!(!short.contains("# [cfg (any"), "{short}");

        assert!(long.contains("TestBudget :: Heavy . timeout"), "{long}");
        assert!(
            long.contains(
                "# [cfg_attr (not (feature = \"flash\") , ignore = \"real-clock run on demand\")]"
            ),
            "{long}"
        );

        assert!(
            apple.contains("# [cfg (any (target_os = \"macos\" , target_os = \"ios\"))]"),
            "{apple}"
        );
        for (name, text, selected) in [("short", short, false), ("apple", apple, true)] {
            assert_eq!(
                !text.contains("not selected for Miri"),
                selected,
                "{name}: {text}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_ignore_applies_to_the_emitted_test() -> syn::Result<()> {
        let tests = emitted_test_sources(
            r#"native, flash(false), timeout(Long), ignore(flash, "real-clock CPU work; runs in real-clock lane")"#,
            "fn contract() {}",
        )?;
        let [(_, source)] = &tests[..] else {
            panic!("one test: {tests:?}");
        };
        assert!(
            source.contains(
                "# [cfg_attr (feature = \"flash\" , ignore = \"real-clock CPU work; runs in real-clock lane\")]"
            ),
            "{source}"
        );
        Ok(())
    }

    #[test]
    fn case_platform_aliases_expand_inside_predicates() -> syn::Result<()> {
        for (predicate, expected) in [
            ("android", "target_os = \"android\""),
            ("not(wasm)", "not (target_arch = \"wasm32\")"),
            (
                "any(miri, feature = \"stretch-bungee\")",
                "any (miri , feature = \"stretch-bungee\")",
            ),
            (
                "all(apple, not(flash))",
                "all (any (target_os = \"macos\" , target_os = \"ios\") , not (feature = \"flash\"))",
            ),
        ] {
            let source =
                format!("#[case::only(1; cfg({predicate}))]\nfn contract(#[case] value: u8) {{}}");
            let tests = emitted_test_sources("native", &source)?;
            let [(_, text)] = &tests[..] else {
                panic!("{predicate}: {tests:?}");
            };
            assert!(
                text.contains(&format!("# [cfg ({expected})]")),
                "{predicate}: {text}"
            );
        }
        Ok(())
    }

    #[test]
    fn case_can_combine_platform_with_cfg_option() -> syn::Result<()> {
        let tests = emitted_test_sources(
            "native",
            r#"#[case::apple(platform = apple, 1; cfg(feature = "apple"))]
        fn contract(#[case] value: u8) {}"#,
        )?;
        let [(name, text)] = &tests[..] else {
            panic!("expected one emitted test: {tests:?}");
        };
        assert_eq!(name, "platform_apple_contract_apple");
        assert!(text.contains("# [cfg (any (target_os = \"macos\" , target_os = \"ios\"))]"));
        assert!(text.contains("# [cfg (feature = \"apple\")]"));
        Ok(())
    }

    #[test]
    fn malformed_case_options_are_compile_errors() -> syn::Result<()> {
        for case in [
            "#[case::x(1; retries(3))]",
            "#[case::x(1; timeout(Long), timeout(Heavy))]",
            "#[case::x(1; timeout(Duration::from_secs(5)))]",
            "#[case::x(1; timeout(Short))]",
            "#[case::x(1; cfg(maybe(flash)))]",
            "#[case::x(1; cfg(not()))]",
            "#[case::x(1; cfg(not(flash, apple)))]",
            "#[case::x(1; ignore(flash))]",
            "#[case::x(1; miri, miri)]",
        ] {
            let function = syn::parse_str(&format!("{case}\nfn contract(#[case] value: u8) {{}}"))?;
            assert!(
                generate(syn::parse_str("native")?, function).is_err(),
                "accepted {case}"
            );
        }
        Ok(())
    }
}
