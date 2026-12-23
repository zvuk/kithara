use kithara_test_args::{TestArgs, TestFlags};
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{Attribute, Ident, ReturnType};

use super::{
    fixture_args::Preamble,
    shared::{
        finalize_body, make_ambient_stmt, make_binary_resident_stmt, make_clock_measurement_stmt,
        make_clock_metadata_stmt, make_dedicated_worker_config, make_hang_budget,
        make_hard_timeout_watchdog, make_runtime_builder, make_selenium_attrs, make_serial_attr,
        make_test_setup, make_timeout_diagnostic, make_wasm_serial_guard, sync_test_body,
        wrap_with_model, wrap_with_soft_fail, wrap_with_timeout,
    },
};

/// Emit a native async test with a timeout using a **manual tokio runtime**.
///
/// Why: `#[tokio::test]` creates a runtime whose `Drop` waits indefinitely for
/// `spawn_blocking` tasks.  If the test body spawns a blocking thread that
/// outlives the timeout, the runtime shutdown hangs forever - even though
/// `tokio::time::timeout` already fired and panicked.
///
/// This function generates a **sync** `#[test]` fn that:
/// 1. Spawns a watchdog thread **outside** the tokio runtime.
/// 2. Creates the runtime manually.
/// 3. Runs the async body inside `block_on` under a wall deadline and a
///    scenario budget.
/// 4. Catches panics through `catch_unwind` so we can call `shutdown_timeout`
///    before re-raising.
/// 5. Calls `runtime.shutdown_timeout(100ms)` - never blocks on zombies.
/// 6. The lifecycle guard completes after teardown. The watchdog reports the
///    active phase if the hard deadline expires first.
pub(crate) fn emit_async_timeout_test(
    fn_name: &Ident,
    vis: &syn::Visibility,
    ret_type: &ReturnType,
    remaining_attrs: &[&Attribute],
    body: &Preamble,
    args: &TestArgs,
    serial_attr: &TokenStream2,
) -> TokenStream2 {
    let dur = super::timeout::resolve(args);
    let wall = super::timeout::resolve_wall(args);
    let fn_name_str = fn_name.to_string();
    let wall_budget = format_ident!("__wall_dur");
    let scenario_budget = format_ident!("__timeout_dur");
    let wall_timeout = make_timeout_diagnostic(&fn_name_str, &wall_budget, "wall-timeout");
    let wall_timeout = quote! {{
        __test_lifecycle.enter(::kithara_test_utils::hang::TestPhase::Diagnostics);
        #wall_timeout
    }};
    let scenario_timeout = make_timeout_diagnostic(&fn_name_str, &scenario_budget, "wall-timeout");
    let scenario_timeout = quote! {{
        __test_lifecycle.enter(::kithara_test_utils::hang::TestPhase::Diagnostics);
        #scenario_timeout
    }};
    let scoped = body.scoped(true);
    let body = &body.body;
    let timeout_panic_arm = if args.soft_fail_patterns().is_empty() {
        quote! {
            Err(__payload) => ::std::panic::resume_unwind(__payload),
        }
    } else {
        let patterns = args.soft_fail_patterns();
        quote! {
            Err(__panic) => {
                let __msg = if let Some(s) = __panic.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = __panic.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                if ::kithara_test_utils::hang::soft_fail_tolerates(
                    #fn_name_str,
                    &[#(#patterns),*],
                    &__msg,
                ) {
                    eprintln!("[SOFT FAIL] {}: {}", #fn_name_str, __msg);
                } else {
                    ::std::panic::resume_unwind(__panic);
                }
            }
        }
    };

    let braced = quote! { { #body } };
    let inner_body = if !args.soft_fail_patterns().is_empty() {
        wrap_with_soft_fail(&braced, fn_name, true, args.soft_fail_patterns(), false)
    } else {
        braced
    };

    let hang_budget = make_hang_budget(args.hang_timeout_secs());
    let hard_timeout_watchdog = make_hard_timeout_watchdog(&fn_name_str);
    let selenium_attr = make_selenium_attrs(args);
    let runtime_builder = make_runtime_builder(args);
    let flash = args.flash().unwrap_or(true);

    // Installing the subscriber parses filter directives and allocates. The
    // real-time sanitizer checks every poll of the test future, and the first
    // test to reach this - whichever it happens to be - was reported as an
    // unsafe `malloc` in a real-time context. Process-wide setup belongs
    // before the future exists.
    let test_setup = make_test_setup(args, remaining_attrs);
    let clock_measurement = make_clock_measurement_stmt(args, fn_name);
    let clock_metadata = make_clock_metadata_stmt(fn_name);
    let resident = make_binary_resident_stmt();
    // The body future is boxed where it enters the chain. Every wrapper
    // above would otherwise store the whole body again, and a body that
    // joins several large futures then overflows the libtest thread's two
    // megabytes of stack.
    let runtime_body = quote! {
        {
            #test_setup
            let __rt = #runtime_builder;
            let __result = ::std::panic::catch_unwind(
                ::std::panic::AssertUnwindSafe(|| {
                    #scoped
                    __test_lifecycle.enter(::kithara_test_utils::hang::TestPhase::Body);
                    __rt.block_on(
                        ::kithara_test_utils::kithara_platform::flash::participate(
                            async {
                                let __wall_started =
                                    ::kithara_test_utils::kithara_platform::time::WallInstant::now();
                                // Two deadlines on two clocks. The wall deadline is
                                // polled outside the Flash scopes, so it takes a
                                // real timer and cuts a hung body off at the wall
                                // budget. The scenario budget runs inside them,
                                // read off the test's own clock, virtual under
                                // Flash. It is never armed there: an armed
                                // deadline would be the engine's next event as
                                // soon as every participant parks.
                                let __outcome =
                                    ::kithara_test_utils::kithara_platform::time::timeout(
                                        __wall_dur,
                                        ::kithara_test_utils::kithara_platform::flash::with_ambient(
                                            #flash,
                                            ::kithara_test_utils::kithara_platform::flash::dynamic(
                                                #flash,
                                                ::kithara_test_utils::test::within_budget(
                                                    __timeout_dur,
                                                    ::kithara_test_utils::no_block::watch_root(
                                                        #fn_name_str,
                                                        ::std::boxed::Box::pin(async {
                                                            #inner_body
                                                        }),
                                                    ),
                                                ),
                                            ),
                                        ),
                                    )
                                    .await;
                                match __outcome {
                                    Ok(Ok(__v)) if __wall_started.elapsed() <= __wall_dur => __v,
                                    Ok(Ok(_)) | Err(_) => #wall_timeout,
                                    Ok(Err(_)) => #scenario_timeout,
                                }
                            },
                            ::core::panic::Location::caller(),
                        ),
                    )
                })
            );

            __test_lifecycle.enter(::kithara_test_utils::hang::TestPhase::Shutdown);
            __rt.shutdown_timeout(::std::time::Duration::from_millis(100));
            __test_lifecycle.enter(::kithara_test_utils::hang::TestPhase::Teardown);

            match __result {
                Ok(__v) => __v,
                #timeout_panic_arm
            }
        }
    };
    let runtime_body = wrap_with_model(&runtime_body, args, fn_name);

    quote! {
        #(#remaining_attrs)*
        #serial_attr
        #selenium_attr
        #[cfg(not(target_arch = "wasm32"))]
        #[test]
        #vis fn #fn_name() #ret_type {
            #resident
            #clock_metadata
            #hang_budget

            let __timeout_dur: ::std::time::Duration = #dur;
            let __wall_dur: ::std::time::Duration = #wall;

            let __test_lifecycle = ::kithara_test_utils::hang::TestLifecycle::new();
            #hard_timeout_watchdog
            #clock_measurement
            #runtime_body
        }
    }
}

/// Emit a single browser test pair: WASM side (with `tokio::ensure_thread_pool`) and
/// optional native side. Returns one or two `#[cfg]`-gated functions.
#[expect(clippy::too_many_arguments)]
pub(crate) fn emit_browser_test(
    fn_name: &Ident,
    vis: &syn::Visibility,
    ret_type: &ReturnType,
    remaining_attrs: &[&Attribute],
    is_async: bool,
    preamble: &Preamble,
    body_stmts: &[syn::Stmt],
    args: &TestArgs,
    browser_only: bool,
) -> TokenStream2 {
    let mut output = TokenStream2::new();
    let serial_attr = make_serial_attr(args);
    let test_setup = make_test_setup(args, remaining_attrs);

    output.extend(make_dedicated_worker_config(remaining_attrs));

    // wasm emission: no per-poll `with_ambient`, the body-held scope is the
    // sole ambient writer - KEEP it (same for the native sync branch below).
    let ambient = make_ambient_stmt(args);
    let scoped = preamble.scoped(false);
    let bindings = &preamble.body;
    let wasm_body = quote! {
        #test_setup
        ::kithara_test_utils::kithara_platform::tokio::ensure_thread_pool().await;
        #scoped
        #bindings
        #ambient
        #(#body_stmts)*
    };
    let wasm_with_timeout = wrap_with_timeout(&wasm_body, args, true, fn_name, ret_type);
    let wasm_wrapped = finalize_body(&wasm_with_timeout, args, fn_name, true, false);
    let wasm_serial_guard = make_wasm_serial_guard(args);
    output.extend(quote! {
        #(#remaining_attrs)*
        #[cfg(target_arch = "wasm32")]
        #[wasm_bindgen_test::wasm_bindgen_test]
        #vis async fn #fn_name() #ret_type {
            #wasm_serial_guard
            #wasm_wrapped
        }
    });

    if !browser_only {
        let native_is_async = is_async || args.flags().contains(TestFlags::TOKIO);
        // Plain body for the async-native branches: their sole ambient holder
        // is the per-poll `with_ambient` inside the emitted runtime wrapper.
        // Tracing setup belongs to the native timeout emitter.
        let native_body = preamble.with_body(body_stmts);

        if native_is_async {
            output.extend(emit_async_timeout_test(
                fn_name,
                vis,
                ret_type,
                remaining_attrs,
                &native_body,
                args,
                &serial_attr,
            ));
        } else {
            let sync_body =
                super::shared::wrap_with_sync_participation(&quote! { #(#body_stmts)* }, args);
            let native_body_held = quote! { #test_setup #scoped #bindings #ambient #sync_body };
            let native_wrapped =
                sync_test_body(&native_body_held, args, fn_name, ret_type, remaining_attrs);
            output.extend(quote! {
                #(#remaining_attrs)*
                #serial_attr
                #[cfg(not(target_arch = "wasm32"))]
                #[test]
                #vis fn #fn_name() #native_wrapped
            });
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use proc_macro2::TokenStream as TokenStream2;
    use syn::{Ident, ReturnType, Visibility, parse_quote};

    use super::{TestArgs, emit_async_timeout_test};
    use crate::test::fixture_args::make_preamble;

    #[test]
    fn hard_timeout_tracks_body_diagnostics_and_shutdown_in_order() -> syn::Result<()> {
        let expanded = emit_async_timeout_test(
            &parse_quote!(phase_case),
            &Visibility::Inherited,
            &ReturnType::Default,
            &[],
            &make_preamble(&[], None),
            &syn::parse_str::<TestArgs>("tokio, timeout(Quick)")?,
            &TokenStream2::new(),
        )
        .to_string();
        assert!(expanded.contains("TestLifecycle :: new"), "{expanded}");
        let body = expanded.find("TestPhase :: Body").expect("body phase");
        let run = expanded.find("__rt . block_on").expect("run body");
        let diagnostics = expanded
            .rfind("TestPhase :: Diagnostics")
            .expect("diagnostic phase");
        let capture = expanded
            .rfind("record_test_hang")
            .expect("capture diagnostic");
        let shutdown = expanded
            .find("TestPhase :: Shutdown")
            .expect("shutdown phase");
        let stop = expanded
            .find("__rt . shutdown_timeout")
            .expect("shutdown runtime");
        assert!(body < run && run < diagnostics && diagnostics < capture);
        assert!(capture < shutdown && shutdown < stop);
        assert!(
            !expanded.contains("runtime shutdown blocked"),
            "phase owns attribution"
        );
        Ok(())
    }

    #[test]
    fn native_timeout_emitter_records_wall_and_hard_hangs() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, timeout(Long)")?;
        let name: Ident = parse_quote!(stress_case);
        let visibility = Visibility::Inherited;
        let return_type = ReturnType::Default;
        let attributes = [];
        let body = make_preamble(&[], None);
        let serial = TokenStream2::new();

        let expanded = emit_async_timeout_test(
            &name,
            &visibility,
            &return_type,
            &attributes,
            &body,
            &args,
            &serial,
        )
        .to_string();

        assert!(!expanded.contains("PreKillGuard"));
        assert!(expanded.contains("record_test_hang"));
        assert!(expanded.contains("wall-timeout"));
        assert!(expanded.contains("hard-timeout"));
        Ok(())
    }

    #[test]
    fn native_async_code_is_resident_before_the_deadline_is_armed() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, timeout(Quick), hang_timeout_secs(1)")?;
        let name: Ident = parse_quote!(cold_binary);
        let expanded = emit_async_timeout_test(
            &name,
            &Visibility::Inherited,
            &ReturnType::Default,
            &[],
            &make_preamble(&[], None),
            &args,
            &TokenStream2::new(),
        )
        .to_string();

        let resident = expanded.find("make_binary_resident");
        let function = syn::parse_str::<syn::ItemFn>(&expanded)?;
        let Some(syn::Stmt::Expr(syn::Expr::Call(call), _)) = function.block.stmts.first() else {
            panic!("residency must be the outer wrapper's first operation: {expanded}");
        };
        let syn::Expr::Path(path) = call.func.as_ref() else {
            panic!("residency must run before setup or watchdogs: {expanded}");
        };
        assert!(
            path.path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "make_binary_resident"),
            "{expanded}"
        );
        for deadline in [
            "black_box",
            "override_timeout",
            "spawn_excluded",
            "time :: timeout",
        ] {
            let armed = expanded.find(deadline);
            assert!(
                resident
                    .zip(armed)
                    .is_some_and(|(resident, armed)| resident < armed),
                "residency must precede {deadline}: {expanded}"
            );
        }
        Ok(())
    }

    #[test]
    fn native_timeout_emitter_checks_wall_elapsed_after_completion() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, timeout(Quick)")?;
        let name: Ident = parse_quote!(single_slow_poll);
        let expanded = emit_async_timeout_test(
            &name,
            &Visibility::Inherited,
            &ReturnType::Default,
            &[],
            &make_preamble(&[], None),
            &args,
            &TokenStream2::new(),
        )
        .to_string();

        assert!(expanded.contains("WallInstant :: now ()"));
        // The scenario budget is read off the clock, never armed as a timer.
        assert!(expanded.contains("within_budget (__timeout_dur ,"));
        assert!(!expanded.contains("time :: timeout (__timeout_dur ,"));
        // Real time is cut off at the wall budget, not only checked afterwards.
        assert!(expanded.contains("time :: timeout (__wall_dur ,"));
        assert!(expanded.contains("__wall_started . elapsed () <= __wall_dur"));
        assert!(
            !expanded.contains("elapsed () <= __timeout_dur"),
            "{expanded}"
        );
        // The backstop counts real seconds, so it follows the wall budget.
        assert!(expanded.contains("const HARD_TIMEOUT_SHUTDOWN_GRACE_SECS : u64 = 3"));
        assert!(expanded.contains("__wall_dur . saturating_add"));
        assert!(expanded.contains("Duration :: from_secs (HARD_TIMEOUT_SHUTDOWN_GRACE_SECS"));
        Ok(())
    }

    #[test]
    fn a_native_async_body_is_boxed_where_it_enters_the_chain() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, timeout(Long)")?;
        let name: Ident = parse_quote!(joined_body);
        let expanded = emit_async_timeout_test(
            &name,
            &Visibility::Inherited,
            &ReturnType::Default,
            &[],
            &make_preamble(&[], None),
            &args,
            &TokenStream2::new(),
        )
        .to_string();

        let watched = expanded
            .find("no_block :: watch_root (")
            .expect("body watcher");
        let body = watched + expanded[watched..].find("async {").expect("body future");
        assert!(expanded[..body].ends_with("Box :: pin ("), "{expanded}");
        Ok(())
    }

    #[test]
    fn native_timeout_emitter_reads_the_budget_inside_the_flash_scopes() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("tokio, timeout(Long)")?;
        let name: Ident = parse_quote!(long_scenario);
        let expanded = emit_async_timeout_test(
            &name,
            &Visibility::Inherited,
            &ReturnType::Default,
            &[],
            &make_preamble(&[], None),
            &args,
            &TokenStream2::new(),
        )
        .to_string();

        // The wall deadline is armed as a timer outside the Flash scopes and
        // counts real time. The scenario budget sits inside them: it reads the
        // test's own clock, virtual under Flash, and arms nothing there.
        let wall = expanded
            .find("time :: timeout (__wall_dur ,")
            .expect("wall deadline");
        let ambient = expanded
            .find("flash :: with_ambient (")
            .expect("ambient scope");
        let dynamic = expanded.find("flash :: dynamic (").expect("dynamic scope");
        let budget = expanded
            .find("within_budget (__timeout_dur ,")
            .expect("scenario budget");
        let body = expanded.find("no_block :: watch_root (").expect("body");
        assert!(
            wall < ambient && ambient < dynamic && dynamic < budget && budget < body,
            "{expanded}"
        );
        assert!(
            !expanded.contains("time :: timeout (__timeout_dur ,"),
            "{expanded}"
        );
        Ok(())
    }
}
