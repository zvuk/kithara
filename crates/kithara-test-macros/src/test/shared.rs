#![allow(
    clippy::option_if_let_else,
    reason = "match is more readable for these quote!-emitting branches"
)]

use kithara_test_args::{TestArgs, TestFlags};
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{
    Attribute, CapturedParam, Generics, Ident, Meta, PreciseCapture, ReturnType, Token, Type,
    TypeParamBound,
    ext::IdentExt as _,
    parse_quote,
    punctuated::Punctuated,
    visit_mut::{self, VisitMut},
};

pub(crate) fn make_serial_attr(args: &TestArgs) -> TokenStream2 {
    if args.flags().contains(TestFlags::SERIAL) {
        quote! {
            #[::kithara_test_utils::serial_test::serial(crate = ::kithara_test_utils::serial_test)]
        }
    } else {
        quote! {}
    }
}

/// WASM counterpart of [`make_serial_attr`]: `serial_test` drives native
/// threads, which a browser test binary does not have, so the body takes an
/// async lock instead. The lock is declared right here, next to the `await`
/// that takes it - it has one caller and needs no home of its own.
pub(crate) fn make_wasm_serial_guard(args: &TestArgs) -> TokenStream2 {
    if args.flags().contains(TestFlags::SERIAL) {
        quote! {
            static KITHARA_WASM_SERIAL:
                ::kithara_test_utils::kithara_platform::AsyncMutex<()> =
                ::kithara_test_utils::kithara_platform::AsyncMutex::new(());
            let _kithara_wasm_serial_guard = KITHARA_WASM_SERIAL.lock().await;
        }
    } else {
        quote! {}
    }
}

/// Generate the tokio runtime builder expression.
///
/// Uses `new_multi_thread().worker_threads(2)` when `multi_thread` or `selenium`
/// is set; otherwise uses `new_current_thread()`.
///
/// Under Miri the runtime gets a timer and no reactor. `enable_all` builds the
/// I/O driver and invokes the host event-loop syscall (`kqueue` or
/// `epoll_create1`). Miri rejects that syscall and aborts the test binary.
/// Crates run under Miri hold atomics, not sockets, so the timer suffices.
pub(crate) fn make_runtime_builder(args: &TestArgs) -> TokenStream2 {
    // Each constructor is taken on its own line: they return the builder by
    // value and every method after them borrows it, so naming one expression
    // that ends in a method call would bind a reference to a temporary.
    let (base, threads) = if args.flags().contains(TestFlags::MULTI_THREAD) {
        (
            quote! {
                ::kithara_test_utils::kithara_platform::tokio::runtime::Builder::new_multi_thread()
            },
            quote! { builder.worker_threads(2); },
        )
    } else {
        (
            quote! {
                ::kithara_test_utils::kithara_platform::tokio::runtime::Builder::new_current_thread()
            },
            TokenStream2::new(),
        )
    };
    quote! {
        {
            let mut builder = #base;
            #threads
            #[cfg(not(miri))]
            builder.enable_all();
            #[cfg(miri)]
            builder.enable_time();
            builder.build().expect("kithara test runtime")
        }
    }
}

/// Body-held flash mode - ONLY for emit paths without a per-poll
/// `with_ambient` wrapper (native sync, wasm), where it is the sole ambient
/// writer of the body. The active guard follows ambient so ordinary platform
/// time calls select the virtual clock. Async-native emissions must NOT carry
/// these guards: a body-held scope inside the cancellable timeout tears down
/// non-LIFO on `Elapsed`.
pub(crate) fn make_ambient_stmt(args: &TestArgs) -> TokenStream2 {
    let flash = args.flash().unwrap_or(true);
    quote! {
        let __flash_ambient =
            ::kithara_test_utils::kithara_platform::flash::ambient_scope(#flash);
        let __flash_active =
            ::kithara_test_utils::kithara_platform::flash::enter_dynamic(#flash);
    }
}

pub(crate) fn make_clock_measurement_stmt(args: &TestArgs, fn_name: &Ident) -> TokenStream2 {
    let name = fn_name.unraw().to_string();
    let flash = args.flash().unwrap_or(true);
    quote! {
        let __kithara_clock_measurement =
            ::kithara_test_utils::test::ClockMeasurement::start(
                concat!(module_path!(), "::", #name),
                #flash,
            );
    }
}

/// Declare clock instrumentation independently of runtime measurement output.
pub(crate) fn make_clock_metadata_stmt(fn_name: &Ident) -> TokenStream2 {
    let name = fn_name.unraw().to_string();
    let marker = kithara_test_args::CLOCK_TEST_MARKER;
    quote! {
        ::core::hint::black_box(concat!(#marker, module_path!(), "::", #name, #marker));
    }
}

/// Native synchronous statements own credit after their ambient scope is installed.
pub(crate) fn wrap_with_sync_participation(body: &TokenStream2, args: &TestArgs) -> TokenStream2 {
    if args.flags().contains(TestFlags::LOOM) || args.flash() == Some(false) {
        return body.clone();
    }
    quote! {
        #[cfg(not(target_arch = "wasm32"))]
        {
            ::kithara_test_utils::kithara_platform::flash::participate_sync(|| { #body })
        }
        #[cfg(target_arch = "wasm32")]
        { #body }
    }
}

/// Per-test process setup, spliced as statements into the test body's scope:
/// the log subscriber, then the `load` feature's CPU contention held until
/// the body ends.
pub(crate) fn make_test_setup(args: &TestArgs, remaining_attrs: &[&Attribute]) -> TokenStream2 {
    let init = if let Some(filter) = args.tracing_filter() {
        quote! {
            ::kithara_test_utils::test::setup_tracing_with_filter(#filter);
        }
    } else {
        quote! {
            ::kithara_test_utils::test::setup_tracing();
        }
    };
    // `#[should_panic]` makes the panic the contract: the panic-dump hook must
    // not record it as evidence.
    let expected_panic = expects_panic(remaining_attrs).then(|| {
        quote! {
            #[cfg(not(target_arch = "wasm32"))]
            ::kithara_test_utils::hang::suppress_expected_panic_dumps();
        }
    });
    let patterns = args.soft_fail_patterns();
    let soft_fail = (!patterns.is_empty()).then(|| {
        quote! {
            #[cfg(not(target_arch = "wasm32"))]
            ::kithara_test_utils::hang::suppress_soft_fail_panic_dumps(&[#(#patterns),*]);
        }
    });
    quote! {
        #init
        #expected_panic
        #soft_fail
        #[cfg(not(target_arch = "wasm32"))]
        let _kithara_test_load = ::kithara_test_utils::load::LoadGuard::start();
    }
}

/// rustc expands `cfg_attr` for the consumer target before invoking the attribute macro.
fn expects_panic(remaining_attrs: &[&Attribute]) -> bool {
    remaining_attrs
        .iter()
        .any(|attr| attr.path().is_ident("should_panic"))
}

/// Pages the test binary's code in before a deadline is armed, so a budget
/// measures the body rather than a cold page cache. Emitted only where that
/// cost was observed.
pub(crate) fn make_binary_resident_stmt() -> TokenStream2 {
    quote! {
        #[cfg(all(target_os = "linux", not(miri)))]
        ::kithara_test_utils::test::make_binary_resident();
    }
}

/// Warm up the global backtrace symbolizer cache before the sync deadline starts.
/// Under `RUST_BACKTRACE=1`, the first panic opens the binary and parses symbols before unwinding.
fn make_backtrace_warmup_stmt(args: &TestArgs, remaining_attrs: &[&Attribute]) -> TokenStream2 {
    if !expects_panic(remaining_attrs) && args.soft_fail_patterns().is_empty() {
        return TokenStream2::new();
    }
    quote! {
        #[cfg(all(not(target_arch = "wasm32"), not(miri)))]
        {
            let _exclusion = ::kithara_test_utils::memory::exclude_current_thread();
            if ::std::env::var_os("RUST_BACKTRACE").is_some_and(|__value| __value != "0") {
                let _ = ::std::string::ToString::to_string(
                    &::std::backtrace::Backtrace::force_capture(),
                );
            }
        }
    }
}

pub(crate) fn make_prekill_guard(fn_name: &Ident) -> TokenStream2 {
    let fn_name = fn_name.to_string();
    quote! {
        #[cfg(not(target_arch = "wasm32"))]
        let _kithara_prekill_guard =
            ::kithara_test_utils::hang::PreKillGuard::new(#fn_name);
    }
}

pub(crate) fn wrap_with_model(
    body: &TokenStream2,
    args: &TestArgs,
    fn_name: &Ident,
) -> TokenStream2 {
    if !args.flags().contains(TestFlags::LOOM) {
        return body.clone();
    }
    let clock_measurement = make_clock_measurement_stmt(args, fn_name);
    quote! {
        {
            ::kithara_test_utils::kithara_platform::__private::model(move || {
                #clock_measurement
                #body
            })
        }
    }
}

/// Selenium tests no longer auto-inject `#[ignore]`. The suite runs only when
/// `just test run --lane=selenium-firefox` selects it. Plain `cargo test`
/// skips them through platform gating.
pub(crate) fn make_selenium_attrs(_args: &TestArgs) -> TokenStream2 {
    quote! {}
}

/// Emit a `const _: ()` block that tells the Wasm test runner to run the binary
/// in a dedicated Web Worker instead of on the page. More than one copy is harmless - the
/// anonymous `const _` wrapper prevents name collisions, and the linker merges
/// the `__wasm_bindgen_test_unstable` section entries.
pub(crate) fn make_dedicated_worker_config(attributes: &[&Attribute]) -> TokenStream2 {
    let conditions = attributes
        .iter()
        .filter_map(|attr| availability_meta(&attr.meta));
    quote! {
        #(#[#conditions])*
        #[cfg(target_arch = "wasm32")]
        const _: () = {
            #[unsafe(link_section = "__wasm_bindgen_test_unstable")]
            pub static __WBG_TEST_RUN_IN_DEDICATED_WORKER: [u8; 1] = [0x02u8];
        };
    }
}

fn availability_meta(meta: &Meta) -> Option<Meta> {
    if meta.path().is_ident("cfg") {
        return Some(meta.clone());
    }
    let Meta::List(list) = meta else {
        return None;
    };
    if !list.path.is_ident("cfg_attr") {
        return None;
    }
    let nested = list
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?;
    let condition = nested.first()?;
    let guards: Vec<Meta> = nested
        .iter()
        .skip(1)
        .filter_map(availability_meta)
        .collect();
    (!guards.is_empty()).then(|| syn::parse_quote!(cfg_attr(#condition, #(#guards),*)))
}

#[derive(Default)]
struct ReturnGenerics {
    generics: Generics,
}

impl VisitMut for ReturnGenerics {
    fn visit_type_mut(&mut self, ty: &mut Type) {
        visit_mut::visit_type_mut(self, ty);
        if let Type::ImplTrait(opaque) = ty {
            let ident = format_ident!("__KitharaReturn{}", self.generics.params.len());
            let bounds = opaque
                .bounds
                .iter()
                .filter(|bound| !matches!(bound, TypeParamBound::PreciseCapture(_)));
            self.generics
                .params
                .push(parse_quote!(#ident: #(#bounds)+*));
            *ty = parse_quote!(#ident);
        }
    }
}

struct ReturnCaptures<'a> {
    parameters: &'a [Ident],
}

impl VisitMut for ReturnCaptures<'_> {
    fn visit_precise_capture_mut(&mut self, capture: &mut PreciseCapture) {
        capture
            .params
            .extend(self.parameters.iter().cloned().map(CapturedParam::Ident));
    }
}

/// Type the capturing body through a function signature, lifting opaque types
/// into bounded parameters so they never appear in a closure return annotation.
fn sync_body_function(ret_type: &ReturnType) -> TokenStream2 {
    let mut input_type = ret_type.clone();
    let mut returns = ReturnGenerics::default();
    returns.visit_return_type_mut(&mut input_type);
    let mut generics = returns.generics;
    generics.params.push(parse_quote!(__KitharaWork));
    generics
        .make_where_clause()
        .predicates
        .push(parse_quote!(__KitharaWork: ::core::ops::FnOnce() #input_type));
    let parameters = generics
        .type_params()
        .map(|param| param.ident.clone())
        .collect::<Vec<_>>();
    let mut output_type = ret_type.clone();
    ReturnCaptures {
        parameters: &parameters,
    }
    .visit_return_type_mut(&mut output_type);
    let (generics, _, constraints) = generics.split_for_impl();
    quote! {
        fn __run_body #generics(__work: __KitharaWork) #output_type #constraints {
            __work()
        }
    }
}

/// Record the hang, then panic with the budget that ran out. `budget` is the
/// `Duration` binding in the scope this is emitted into.
pub(crate) fn make_timeout_diagnostic(fn_name: &str, budget: &Ident, kind: &str) -> TokenStream2 {
    quote! {
        {
            let mut __timeout_diagnostic = format!(
                "test `{}` timed out after {:?}",
                #fn_name, #budget,
            );
            if let Some(__note) =
                ::kithara_test_utils::hang::record_test_hang(#kind, &__timeout_diagnostic)
            {
                __timeout_diagnostic.push_str("; ");
                __timeout_diagnostic.push_str(__note);
            }
            panic!("{}", __timeout_diagnostic)
        }
    }
}

pub(crate) fn wrap_with_timeout(
    body: &TokenStream2,
    args: &TestArgs,
    is_async: bool,
    fn_name: &Ident,
    ret_type: &ReturnType,
) -> TokenStream2 {
    let fn_name_str = fn_name.to_string();
    let dur = super::timeout::resolve(args);
    let wall = super::timeout::resolve_wall(args);
    let prekill_guard = make_prekill_guard(fn_name);
    let wall_budget = format_ident!("__wall_dur");
    let wall_timeout = make_timeout_diagnostic(&fn_name_str, &wall_budget, "wall-timeout");

    if is_async {
        let scenario_budget = format_ident!("__timeout_dur");
        let scenario_timeout =
            make_timeout_diagnostic(&fn_name_str, &scenario_budget, "wall-timeout");
        quote! {
            {
                #prekill_guard
                let __timeout_dur: ::std::time::Duration = #dur;
                let __wall_dur: ::std::time::Duration = #wall;
                let __wall_started =
                    ::kithara_test_utils::kithara_platform::time::WallInstant::now();
                let __body = async { #body };
                // The scenario deadline runs on the test's own clock, virtual
                // under `flash`. `__wall_dur` is the real time the test can
                // spend, and is checked once the body returns.
                let __outcome =
                    ::kithara_test_utils::kithara_platform::time::timeout(__timeout_dur, __body)
                        .await;
                match __outcome {
                    Ok(__v) if __wall_started.elapsed() <= __wall_dur => __v,
                    Ok(_) => #wall_timeout,
                    Err(_) => #scenario_timeout,
                }
            }
        }
    } else {
        let body_function = sync_body_function(ret_type);
        let sync_timeout = make_timeout_diagnostic(&fn_name_str, &wall_budget, "sync-timeout");
        quote! {
            {
                #prekill_guard
                let __wall_dur: ::std::time::Duration = #wall;
                let __body = move || { #body };
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let (handle, __recv) = {
                        let _exclusion =
                            ::kithara_test_utils::memory::exclude_current_thread();
                        let (tx, rx) = ::std::sync::mpsc::channel();
                        let mut __thread_builder = ::std::thread::Builder::new();
                        if let Some(__thread_name) = ::std::thread::current().name() {
                            __thread_builder = __thread_builder.name(__thread_name.to_owned());
                        }
                        let handle = __thread_builder
                            .spawn(move || {
                                // Only the exit code or panic payload crosses threads. The
                                // user's Termination type can contain a non-Send error.
                                let __outcome = ::std::panic::catch_unwind(
                                    ::std::panic::AssertUnwindSafe(|| {
                                        #body_function
                                        ::std::process::Termination::report(__run_body(__body))
                                    }),
                                );
                                let _ = tx.send(__outcome);
                            })
                            .expect("kithara sync test thread");
                        (handle, rx.recv_timeout(__wall_dur))
                    };
                    match __recv {
                        Ok(Ok(__code)) => {
                            handle.join().ok();
                            __code
                        }
                        Ok(Err(__payload)) => {
                            handle.join().ok();
                            ::std::panic::resume_unwind(__payload)
                        }
                        Err(::std::sync::mpsc::RecvTimeoutError::Timeout) => #sync_timeout,
                        Err(::std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            match handle.join() {
                                Err(payload) => ::std::panic::resume_unwind(payload),
                                Ok(_) => unreachable!(),
                            }
                        }
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    #body_function
                    let __started =
                        ::kithara_test_utils::kithara_platform::time::WallInstant::now();
                    let __result = __run_body(__body);
                    if __started.elapsed() > __wall_dur {
                        #sync_timeout
                    }
                    __result
                }
            }
        }
    }
}

/// Arm this test's hang-watchdog budget for as long as the guard lives.
///
/// Uses a process-global atomic instead of `KITHARA_HANG_TIMEOUT_SECS`. A
/// watched function can run on a spawned worker, so the budget must be visible
/// process-wide. Mutating the environment causes UB if another thread reads it.
pub(crate) fn make_hang_budget(secs: Option<u64>) -> TokenStream2 {
    secs.map_or_else(TokenStream2::new, |secs| {
        quote! {
            let __kithara_hang_budget = ::kithara_test_utils::hang::override_timeout(
                ::kithara_test_utils::kithara_platform::time::Duration::from_secs(#secs),
            );
        }
    })
}

/// Backstop for a test that exceeds its wall budget and shutdown grace.
/// The watchdog starts bounded capture, then aborts at the hard deadline
/// if the wrapper is still live.
///
/// Emitted for every target except Miri. The thread counts real seconds while
/// Miri runs much slower, and `abort()` would kill the whole test binary. Under
/// Miri, the lane's job timeout is the backstop.
///
/// Reads `__wall_dur` and `__test_lifecycle` from the enclosing scope. It counts real
/// seconds, following the wall budget rather than a virtual scenario deadline.
/// Capture starts 250 ms before abort, so a dump that fits the lead still publishes.
/// Abort waits up to 250 ms for it. If stderr or capture blocks, abort runs after that bound.
pub(crate) fn make_hard_timeout_watchdog(fn_name: &str) -> TokenStream2 {
    quote! {
        #[cfg(not(miri))]
        {
            // Allow shutdown and hang dumps after the wall budget, before abort.
            const HARD_TIMEOUT_SHUTDOWN_GRACE_SECS: u64 = 3;
            const HARD_TIMEOUT_CAPTURE_LEAD: ::std::time::Duration =
                ::std::time::Duration::from_millis(250);
            let __phase_observer = __test_lifecycle.observer();
            let __fn = #fn_name;
            ::kithara_test_utils::memory::spawn_excluded("kithara-hard-timeout", move || {
                let __hard_budget = __wall_dur.saturating_add(
                    ::std::time::Duration::from_secs(HARD_TIMEOUT_SHUTDOWN_GRACE_SECS),
                );
                let __started = ::kithara_test_utils::kithara_platform::time::WallInstant::now();
                ::std::thread::sleep(
                    __hard_budget.saturating_sub(HARD_TIMEOUT_CAPTURE_LEAD),
                );
                let Some(__operation) = __phase_observer.phase().blocked_operation() else {
                    return;
                };
                let __timeout_diagnostic = format!(
                    "test `{}` exceeded {:?} ({})",
                    __fn, __wall_dur, __operation,
                );
                let _ = ::kithara_test_utils::hang::record_test_hang(
                    "hard-timeout",
                    &__timeout_diagnostic,
                );
                let __remaining = __hard_budget.saturating_sub(__started.elapsed());
                if !__remaining.is_zero() {
                    ::std::thread::sleep(__remaining);
                }
                if __phase_observer.phase().blocked_operation().is_some() {
                    ::std::process::abort();
                }
            })
            .expect("spawn hard-timeout watchdog");
        }
    }
}

/// Wrap body in `catch_unwind`; re-panic unless the message matches a pattern.
///
/// Requires `futures` crate at the call site for async tests.
pub(crate) fn wrap_with_soft_fail(
    body: &TokenStream2,
    fn_name: &Ident,
    is_async: bool,
    patterns: &[String],
    returns_exit_code: bool,
) -> TokenStream2 {
    let name_str = fn_name.to_string();
    let handle_panic = quote! {
        let __msg = if let Some(s) = __panic.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = __panic.downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_string()
        };
        if ::kithara_test_utils::hang::soft_fail_tolerates(#name_str, &[#(#patterns),*], &__msg) {
            eprintln!("[SOFT FAIL] {}: {}", #name_str, __msg);
        } else {
            std::panic::resume_unwind(__panic);
        }
    };

    if is_async {
        quote! {
            {
                let __result = futures::FutureExt::catch_unwind(
                    std::panic::AssertUnwindSafe(async move #body)
                ).await;
                if let Err(__panic) = __result {
                    #handle_panic
                }
            }
        }
    } else if returns_exit_code {
        quote! {
            {
                let __result = std::panic::catch_unwind(
                    std::panic::AssertUnwindSafe(move || #body)
                );
                match __result {
                    Ok(__value) => __value,
                    Err(__panic) => {
                        #handle_panic
                        #[cfg(not(target_arch = "wasm32"))]
                        { ::std::process::ExitCode::SUCCESS }
                    }
                }
            }
        }
    } else {
        quote! {
            {
                let __result = std::panic::catch_unwind(
                    std::panic::AssertUnwindSafe(move || #body)
                );
                if let Err(__panic) = __result {
                    #handle_panic
                }
            }
        }
    }
}

/// Combine clock measurement, hang budget and optional soft-fail wrapping.
pub(crate) fn finalize_body(
    inner: &TokenStream2,
    args: &TestArgs,
    fn_name: &Ident,
    is_async: bool,
    returns_exit_code: bool,
) -> TokenStream2 {
    let hang_budget = make_hang_budget(args.hang_timeout_secs());
    let clock_measurement = if args.flags().contains(TestFlags::LOOM) {
        TokenStream2::new()
    } else {
        make_clock_measurement_stmt(args, fn_name)
    };
    let body = if args.soft_fail_patterns().is_empty() {
        inner.clone()
    } else {
        wrap_with_soft_fail(
            inner,
            fn_name,
            is_async,
            args.soft_fail_patterns(),
            returns_exit_code,
        )
    };
    quote! { { #hang_budget #clock_measurement #body } }
}

/// Only a genuine panic can match `soft_fail`. Adapt a returned failure after the filter.
pub(crate) fn sync_test_body(
    body: &TokenStream2,
    args: &TestArgs,
    fn_name: &Ident,
    ret_type: &ReturnType,
    remaining_attrs: &[&Attribute],
) -> TokenStream2 {
    let resident = make_binary_resident_stmt();
    let backtrace_warmup = make_backtrace_warmup_stmt(args, remaining_attrs);
    let clock_metadata = make_clock_metadata_stmt(fn_name);
    let timed = wrap_with_timeout(body, args, false, fn_name, ret_type);
    let body = finalize_body(&timed, args, fn_name, false, true);
    let unit_guard = expects_panic(remaining_attrs).then(|| {
        quote! {
            #[cfg(not(target_arch = "wasm32"))]
            let _: fn() #ret_type = || ();
        }
    });
    quote! {{
        #resident
        #backtrace_warmup
        #clock_metadata
        #unit_guard
        let __result = #body;
        #[cfg(not(target_arch = "wasm32"))]
        assert!(
            __result == ::std::process::ExitCode::SUCCESS,
            "test body returned a failure exit code"
        );
        #[cfg(target_arch = "wasm32")]
        { __result }
    }}
}

#[cfg(test)]
mod tests {
    use kithara_test_args::TestArgs;
    use quote::quote;
    use syn::{Attribute, Ident, ReturnType, Stmt, parse_quote};

    use super::{
        make_clock_measurement_stmt, make_test_setup, sync_body_function, sync_test_body,
        wrap_with_timeout,
    };

    #[test]
    fn hard_timeout_does_not_write_stderr_on_abort_thread() {
        let expanded = super::make_hard_timeout_watchdog("blocked_output").to_string();
        assert!(
            !expanded.contains("eprintln"),
            "stderr must be handed off: {expanded}"
        );
        assert!(
            !expanded.contains("stderr"),
            "abort thread must not take the stderr lock"
        );
        assert!(expanded.contains("record_test_hang"));
        assert!(expanded.contains("process :: abort"));
    }

    #[test]
    fn sync_body_keeps_the_declared_opaque_return_contract() -> syn::Result<()> {
        let output = parse_quote!(-> impl ::std::fmt::Debug + use<>);
        let function: syn::ItemFn = syn::parse2(sync_body_function(&output))?;
        assert!(matches!(function.sig.output,
            ReturnType::Type(_, ty) if matches!(*ty, syn::Type::ImplTrait(_))
        ));
        Ok(())
    }

    #[test]
    fn clock_measurement_is_emitted_for_every_target() -> syn::Result<()> {
        let name: Ident = parse_quote!(clock_control);
        let statement: Stmt =
            syn::parse2(make_clock_measurement_stmt(&TestArgs::default(), &name))?;
        let Stmt::Local(binding) = statement else {
            panic!("measurement guard must live in the test body scope");
        };
        assert!(binding.attrs.is_empty(), "every target records its body");
        Ok(())
    }

    #[test]
    fn default_budget_native_body_installs_timeout_and_prekill_guard() {
        let name: Ident = parse_quote!(stress_case);

        let expanded = wrap_with_timeout(
            &quote!({}),
            &TestArgs::default(),
            false,
            &name,
            &ReturnType::Default,
        )
        .to_string();

        assert!(expanded.contains("PreKillGuard"));
        assert!(expanded.contains("TestBudget :: Quick"));
        assert!(expanded.contains("recv_timeout"));
        assert!(expanded.contains("stress_case"));
    }

    #[test]
    fn sync_code_is_resident_before_the_deadline_is_armed() -> syn::Result<()> {
        let name: Ident = parse_quote!(cold_binary);
        let args = syn::parse_str::<TestArgs>(
            "timeout(Quick), hang_timeout_secs(1), soft_fail(\"residency\")",
        )?;

        let expanded = sync_test_body(&quote!({}), &args, &name, &ReturnType::Default, &[]);
        let block = syn::parse2::<syn::Block>(expanded.clone())?;
        let Some(Stmt::Expr(syn::Expr::Call(call), _)) = block.stmts.first() else {
            panic!("residency must be the wrapper's first operation: {expanded}");
        };
        let syn::Expr::Path(path) = call.func.as_ref() else {
            panic!("residency must precede setup and guards: {expanded}");
        };
        assert!(
            path.path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "make_binary_resident")
        );

        let expanded = expanded.to_string();
        assert_eq!(expanded.matches("make_binary_resident").count(), 1);
        let resident = expanded.find("make_binary_resident");
        for operation in [
            "black_box",
            "override_timeout",
            "ClockMeasurement :: start",
            "recv_timeout",
            "catch_unwind",
        ] {
            let armed = expanded.find(operation);
            assert!(
                resident
                    .zip(armed)
                    .is_some_and(|(resident, armed)| resident < armed),
                "residency must precede {operation}: {expanded}"
            );
        }
        Ok(())
    }

    #[test]
    fn soft_fail_patterns_are_registered_on_the_body_thread() -> syn::Result<()> {
        let args = syn::parse_str::<TestArgs>("soft_fail(\"expected\", \"timeout\")")?;
        let expanded = make_test_setup(&args, &[]).to_string();
        let registered = expanded
            .split_once("suppress_soft_fail_panic_dumps")
            .map(|(_, call)| call.split_once(';').map_or(call, |(args, _)| args));
        assert!(
            registered
                .is_some_and(|call| call.contains("\"expected\"") && call.contains("\"timeout\"")),
            "{expanded}"
        );

        let plain = make_test_setup(&TestArgs::default(), &[]).to_string();
        assert!(!plain.contains("suppress_soft_fail_panic_dumps"), "{plain}");
        Ok(())
    }

    #[test]
    fn sync_timeout_records_durable_evidence_before_panicking() {
        let name: Ident = parse_quote!(stress_case);
        let mut args = TestArgs::default();
        args.set_timeout(Some(parse_quote!(Long)));

        let expanded =
            wrap_with_timeout(&quote!({}), &args, false, &name, &ReturnType::Default).to_string();

        assert!(expanded.contains("record_test_hang"));
        assert!(expanded.contains("sync-timeout"));
        assert!(expanded.contains("recv_timeout (__wall_dur)"));
        assert!(!expanded.contains("__timeout_dur"), "{expanded}");
        // The diagnostic names the budget binding, not a string literal.
        assert!(
            expanded.contains("\"stress_case\" , __wall_dur ,)"),
            "{expanded}"
        );
        assert!(!expanded.contains("\"__wall_dur\""), "{expanded}");
    }

    #[test]
    fn async_timeout_records_durable_evidence_before_panicking() {
        let name: Ident = parse_quote!(stress_case);
        let mut args = TestArgs::default();
        args.set_timeout(Some(parse_quote!(Long)));

        let expanded =
            wrap_with_timeout(&quote!({}), &args, true, &name, &ReturnType::Default).to_string();

        assert!(expanded.contains("record_test_hang"));
        assert!(expanded.contains("wall-timeout"));
        assert!(expanded.contains("timed out after"));
    }

    #[test]
    fn async_timeout_checks_wall_elapsed_after_completion() {
        let name: Ident = parse_quote!(single_slow_poll);
        let mut args = TestArgs::default();
        args.set_timeout(Some(parse_quote!(Quick)));

        let expanded =
            wrap_with_timeout(&quote!({}), &args, true, &name, &ReturnType::Default).to_string();

        assert!(expanded.contains("WallInstant :: now ()"));
        assert!(expanded.contains("__wall_started . elapsed () <= __wall_dur"));
        // The scenario deadline and the wall budget are separate values: the
        // first is armed on the test's clock, the second bounds real time.
        assert!(expanded.contains("time :: timeout (__timeout_dur ,"));
        assert!(expanded.contains("timeout_for_clock"));
        assert!(
            !expanded.contains("elapsed () <= __timeout_dur"),
            "{expanded}"
        );
    }

    #[test]
    fn sync_expected_panic_warms_backtrace_before_deadline() -> syn::Result<()> {
        let name: Ident = parse_quote!(expected_panic_case);
        let should_panic: Attribute = parse_quote!(#[should_panic(expected = "boom")]);
        let soft_fail: TestArgs = syn::parse_str("soft_fail(\"boom\")")?;
        let default_args = TestArgs::default();
        for (args, attrs) in [
            (&default_args, vec![&should_panic]),
            (&soft_fail, Vec::new()),
        ] {
            let expanded = sync_test_body(&quote!({}), args, &name, &ReturnType::Default, &attrs);
            let block: syn::Block = syn::parse2(expanded.clone())?;
            let Some(Stmt::Expr(syn::Expr::Call(call), _)) = block.stmts.first() else {
                panic!("residency must remain first: {expanded}");
            };
            let syn::Expr::Path(path) = call.func.as_ref() else {
                panic!("residency must precede warmup: {expanded}");
            };
            assert!(
                path.path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "make_binary_resident")
            );
            let Some(warmup_stmt) = block.stmts.get(1) else {
                panic!("warmup block must follow residency: {expanded}");
            };
            let warmup_block = quote!(#warmup_stmt).to_string();
            assert!(
                warmup_block.contains("not (target_arch = \"wasm32\")"),
                "{warmup_block}"
            );
            assert!(warmup_block.contains("not (miri)"), "{warmup_block}");
            let excluded = warmup_block.find("exclude_current_thread ()");
            let env_check = warmup_block
                .find("var_os (\"RUST_BACKTRACE\") . is_some_and (| __value | __value != \"0\")");
            let formatted = warmup_block.find("ToString :: to_string");
            let captured = warmup_block.find("Backtrace :: force_capture ()");
            assert!(
                excluded
                    .zip(env_check)
                    .is_some_and(|(excluded, env_check)| excluded < env_check),
                "{warmup_block}"
            );
            assert!(
                env_check
                    .zip(formatted)
                    .is_some_and(|(env_check, formatted)| env_check < formatted),
                "{warmup_block}"
            );
            assert!(
                formatted
                    .zip(captured)
                    .is_some_and(|(formatted, captured)| formatted < captured),
                "{warmup_block}"
            );
            let text = expanded.to_string();
            assert_eq!(text.matches("exclude_current_thread").count(), 2, "{text}");
            let resident = text.find("make_binary_resident");
            let warmup = text.find("Backtrace :: force_capture");
            assert!(
                resident
                    .zip(warmup)
                    .is_some_and(|(resident, warmup)| resident < warmup),
                "{text}"
            );
            for operation in [
                "ClockMeasurement :: start",
                "PreKillGuard",
                "recv_timeout",
                "catch_unwind",
            ] {
                let armed = text.find(operation);
                assert!(
                    warmup
                        .zip(armed)
                        .is_some_and(|(warmup, armed)| warmup < armed),
                    "warmup must precede {operation}: {text}"
                );
            }
        }
        let plain = sync_test_body(&quote!({}), &default_args, &name, &ReturnType::Default, &[])
            .to_string();
        assert!(!plain.contains("Backtrace :: force_capture"), "{plain}");
        assert!(!plain.contains("RUST_BACKTRACE"), "{plain}");
        assert_eq!(
            plain.matches("exclude_current_thread").count(),
            1,
            "{plain}"
        );
        Ok(())
    }
}
