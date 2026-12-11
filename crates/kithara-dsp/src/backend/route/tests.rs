use std::{
    collections::BTreeSet,
    mem::{Discriminant, discriminant},
};

use fearless_simd::{Level, Simd};
use kithara_test_utils::kithara;

use super::mechanism::{route, routes};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Form {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    Platform,
    Scalar,
    Simd(Discriminant<Level>),
}

routes! {
    scalar_probe() -> super::Form {
        simd: super::native;
        scalar: super::plain;
        entry: super::scalar_entry;
        targets: [Scalar, Scalar, Scalar];
    }
    simd_probe() -> super::Form {
        simd: super::native;
        scalar: super::plain;
        entry: super::simd_entry;
        targets: [Simd, Simd, Simd];
    }
    target_scalar_apple_probe() -> super::Form {
        simd: super::native;
        scalar: super::plain;
        entry: super::target_scalar_apple_entry;
        targets: [Scalar, Simd, Simd];
    }
    target_simd_apple_probe() -> super::Form {
        simd: super::native;
        scalar: super::plain;
        entry: super::target_simd_apple_entry;
        targets: [Simd, Scalar, Scalar];
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
routes! {
    platform_probe(samples: &mut [f32]) -> super::Form {
        simd: super::native_pcm;
        platform: super::accelerated;
        entry: super::platform_entry;
        targets: [Platform, Platform, Platform];
    }
}

fn plain() -> Form {
    Form::Scalar
}

fn native<S: Simd>(simd: S) -> Form {
    Form::Simd(discriminant(&simd.level()))
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn native_pcm<S: Simd>(simd: S, _: &mut [f32]) -> Form {
    native(simd)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn accelerated(samples: &mut [f32]) -> Form {
    assert_eq!(
        crate::backend::accelerate::affine(samples, 2.0, 1.0),
        samples.len()
    );
    Form::Platform
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn platform_entry(samples: &mut [f32]) -> Form {
    route!(platform_probe => (samples))
}

fn scalar_entry() -> Form {
    route!(scalar_probe => ())
}

fn simd_entry() -> Form {
    route!(simd_probe => ())
}

fn target_scalar_apple_entry() -> Form {
    route!(target_scalar_apple_probe => ())
}

fn target_simd_apple_entry() -> Form {
    route!(target_simd_apple_probe => ())
}

fn form_name(form: &Form) -> &'static str {
    match form {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        Form::Platform => "platform",
        Form::Scalar => "scalar",
        Form::Simd(_) => "simd",
    }
}

#[kithara::test]
fn apple_os_stateful_route_matches_target_os_before_arch() {
    let selected = super::mechanism::Route::for_apple_os(
        super::mechanism::Route::Platform,
        super::mechanism::Route::Simd,
        super::mechanism::Route::Scalar,
    );
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    assert_eq!(selected.name(), "platform");
    #[cfg(all(
        not(any(target_os = "macos", target_os = "ios")),
        target_arch = "x86_64"
    ))]
    assert_eq!(selected.name(), "simd");
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_arch = "x86_64")))]
    assert_eq!(selected.name(), "scalar");
}

#[kithara::test]
fn entry_executes_the_form_selected_by_its_cell() {
    let native = Form::Simd(discriminant(&Level::new()));
    let fallback = Form::Simd(discriminant(&Level::fallback()));

    // Scalar cell → plain function. Fails if dispatch ignores the cell and
    // always runs the simd arm, or if Scalar were Level::fallback() instead.
    assert_eq!(scalar_entry(), Form::Scalar);
    assert_ne!(scalar_entry(), native);
    assert_ne!(scalar_entry(), fallback);
    assert_eq!(scalar_probe::selected(), form_name(&scalar_entry()));
    assert!(scalar_probe::routes().any(|(name, entry)| name == "entry" && entry() == Form::Scalar));
    assert!(scalar_probe::routes().any(|(name, run)| name == "scalar" && run() == Form::Scalar));

    // Simd cell → native Level::new(). Fails if dispatch ignores the cell and
    // always runs the plain scalar arm, or if Simd were Level::fallback().
    assert_eq!(simd_entry(), native);
    assert_ne!(simd_entry(), Form::Scalar);
    assert_eq!(simd_probe::selected(), form_name(&simd_entry()));
    assert!(simd_probe::routes().any(|(name, entry)| name == "entry" && entry() == native));
    assert!(simd_probe::routes().any(|(name, run)| name == "simd" && run() == native));
    if discriminant(&Level::new()) != discriminant(&Level::fallback()) {
        assert_ne!(simd_entry(), fallback);
    }

    let apple_scalar = target_scalar_apple_entry();
    let apple_simd = target_simd_apple_entry();
    assert_eq!(
        target_scalar_apple_probe::selected(),
        form_name(&apple_scalar)
    );
    assert_eq!(target_simd_apple_probe::selected(), form_name(&apple_simd));
    assert!(
        target_scalar_apple_probe::routes()
            .any(|(name, entry)| name == "entry" && entry() == apple_scalar)
    );
    assert!(
        target_simd_apple_probe::routes()
            .any(|(name, entry)| name == "entry" && entry() == apple_simd)
    );
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    {
        assert_eq!(apple_scalar, Form::Scalar);
        assert_eq!(apple_simd, native);
    }
    #[cfg(not(all(target_vendor = "apple", target_arch = "aarch64")))]
    {
        assert_eq!(apple_scalar, native);
        assert_eq!(apple_simd, Form::Scalar);
    }
}

#[kithara::test(platform = apple)]
fn platform_cell_executes_the_accelerate_form() {
    let mut samples = [0.25, -0.5, 1.0];
    assert_eq!(platform_entry(&mut samples), Form::Platform);
    assert_eq!(platform_probe::selected(), "platform");
    assert_eq!(
        samples.map(f32::to_bits),
        [1.5_f32, 0.0, 3.0].map(f32::to_bits)
    );
    let (_, entry) = platform_probe::routes()
        .find(|(name, _)| *name == "entry")
        .expect("public entry row");
    let mut samples = [0.25, -0.5, 1.0];
    assert_eq!(entry(&mut samples), Form::Platform);
    assert_eq!(
        samples.map(f32::to_bits),
        [1.5_f32, 0.0, 3.0].map(f32::to_bits)
    );
}

// Generic-arm fixtures: the arm forwards the exact declared args (no implicit S). The opaque-state
// forms take the same args as the entry; the prepared-S forms declare S in both generics and args.
pub(crate) mod gen_probe {
    use std::mem::{Discriminant, discriminant};

    use fearless_simd::Simd;

    use super::route;

    pub(crate) struct State<const C: usize> {
        pub(crate) form: Option<Discriminant<Form>>,
        pub(crate) _p: [f32; C],
    }

    #[derive(Debug)]
    pub(crate) enum Form {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        Platform,
        Scalar,
        Simd,
    }

    pub(crate) fn unit<const C: usize, I: std::ops::Deref<Target = [f32]>>(
        s: &mut State<C>,
        _i: &[I; C],
    ) {
        route!(super::unit_probe => (s, _i));
    }

    pub(crate) fn unit_scalar<const C: usize, I: std::ops::Deref<Target = [f32]>>(
        s: &mut State<C>,
        _i: &[I; C],
    ) {
        s.form = Some(discriminant(&Form::Scalar));
    }

    #[inline(always)]
    pub(crate) fn unit_simd<const C: usize, I: std::ops::Deref<Target = [f32]>>(
        s: &mut State<C>,
        _i: &[I; C],
    ) {
        s.form = Some(discriminant(&Form::Simd));
    }

    pub(crate) fn boolean<const C: usize, I: std::ops::Deref<Target = [f32]>>(
        s: &mut State<C>,
        _i: &[I; C],
    ) -> bool {
        route!(super::bool_probe => (s, _i))
    }

    pub(crate) fn boolean_scalar<const C: usize, I: std::ops::Deref<Target = [f32]>>(
        s: &mut State<C>,
        _i: &[I; C],
    ) -> bool {
        s.form = Some(discriminant(&Form::Scalar));
        true
    }

    #[inline(always)]
    pub(crate) fn boolean_simd<const C: usize, I: std::ops::Deref<Target = [f32]>>(
        s: &mut State<C>,
        _i: &[I; C],
    ) -> bool {
        s.form = Some(discriminant(&Form::Simd));
        false
    }

    // The entry obtains the prepared S via the ordinary outer dispatch once, then routes with it.
    pub(crate) fn prepared_entry<S: Simd>(prepared: S, state: &mut State<2>) -> bool {
        route!(super::prepared_probe => (prepared, state))
    }

    pub(crate) fn prepared_scalar<S: Simd>(_prepared: S, state: &mut State<2>) -> bool {
        state.form = Some(discriminant(&Form::Scalar));
        true
    }

    #[inline(always)]
    pub(crate) fn prepared_simd<S: Simd>(_prepared: S, state: &mut State<2>) -> bool {
        state.form = Some(discriminant(&Form::Simd));
        false
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub(crate) fn platform_bool<S: Simd>(_prepared: S, state: &mut State<2>) -> bool {
        state.form = Some(discriminant(&Form::Platform));
        true
    }

    pub(crate) fn platform_entry<S: Simd>(prepared: S, state: &mut State<2>) -> bool {
        route!(super::gen_platform_probe => (prepared, state))
    }
}

routes! { @export
    unit_probe[const C: usize, I: std::ops::Deref<Target = [f32]>](
        s: &mut super::gen_probe::State<C>,
        i: &[I; C],
    ) -> () {
        simd: super::gen_probe::unit_simd;
        scalar: super::gen_probe::unit_scalar;
        entry: super::gen_probe::unit;
        targets: [Scalar, Simd, Simd];
    }
    bool_probe[const C: usize, I: std::ops::Deref<Target = [f32]>](
        s: &mut super::gen_probe::State<C>,
        i: &[I; C],
    ) -> bool {
        simd: super::gen_probe::boolean_simd;
        scalar: super::gen_probe::boolean_scalar;
        entry: super::gen_probe::boolean;
        targets: [Scalar, Simd, Simd];
    }
    prepared_probe[S: fearless_simd::Simd](
        prepared: S,
        state: &mut super::gen_probe::State<2>,
    ) -> bool {
        simd: super::gen_probe::prepared_simd;
        scalar: super::gen_probe::prepared_scalar;
        entry: super::gen_probe::prepared_entry;
        targets: [Scalar, Simd, Simd];
    }
    gen_platform_probe[S: fearless_simd::Simd](
        prepared: S,
        state: &mut super::gen_probe::State<2>,
    ) -> bool {
        simd: super::gen_probe::prepared_simd;
        scalar: super::gen_probe::prepared_scalar;
        platform: super::gen_probe::platform_bool;
        entry: super::gen_probe::platform_entry;
        targets: [Platform, Scalar, Scalar];
    }
}

#[kithara::test]
fn generic_unit_entry_routes_to_selected_form() {
    use std::mem::discriminant;
    let mut s = gen_probe::State::<2> {
        form: None,
        _p: [0.0; 2],
    };
    let i = [vec![1.0f32, 2.0], vec![3.0, 4.0]];
    gen_probe::unit(&mut s, &i);
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    assert_eq!(s.form, Some(discriminant(&gen_probe::Form::Scalar)));
    #[cfg(not(all(target_vendor = "apple", target_arch = "aarch64")))]
    assert_eq!(s.form, Some(discriminant(&gen_probe::Form::Simd)));
}

#[kithara::test]
fn generic_bool_entry_routes_to_selected_form() {
    use std::mem::discriminant;
    let mut s = gen_probe::State::<2> {
        form: None,
        _p: [0.0; 2],
    };
    let i = [vec![1.0f32, 2.0], vec![3.0, 4.0]];
    let r = gen_probe::boolean(&mut s, &i);
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    {
        assert!(r, "apple scalar returns true");
        assert_eq!(s.form, Some(discriminant(&gen_probe::Form::Scalar)));
    }
    #[cfg(not(all(target_vendor = "apple", target_arch = "aarch64")))]
    {
        assert!(!r, "non-apple simd returns false");
        assert_eq!(s.form, Some(discriminant(&gen_probe::Form::Simd)));
    }
}

// Prepared-S witness: entry obtains S via ordinary outer dispatch once, then routes with it.
#[kithara::test]
fn generic_prepared_s_entry_routes_to_selected_form() {
    use std::mem::discriminant;
    let mut s = gen_probe::State::<2> {
        form: None,
        _p: [0.0; 2],
    };
    let r = fearless_simd::dispatch!(
        Level::new(),
        simd => gen_probe::prepared_entry(simd, &mut s)
    );
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    {
        assert!(r, "apple scalar returns true");
        assert_eq!(s.form, Some(discriminant(&gen_probe::Form::Scalar)));
    }
    #[cfg(not(all(target_vendor = "apple", target_arch = "aarch64")))]
    {
        assert!(!r, "non-apple simd returns false");
        assert_eq!(s.form, Some(discriminant(&gen_probe::Form::Simd)));
    }
}

// Platform portability: Apple-aarch64 executes the real platform form; every other target
// compiles without the platform path and selects Scalar.
#[kithara::test]
fn generic_platform_entry_routes_to_selected_form() {
    use std::mem::discriminant;
    let mut s = gen_probe::State::<2> {
        form: None,
        _p: [0.0; 2],
    };
    let r = fearless_simd::dispatch!(
        Level::new(),
        simd => gen_probe::platform_entry(simd, &mut s)
    );
    assert!(r, "platform and scalar forms return true");
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    assert_eq!(s.form, Some(discriminant(&gen_probe::Form::Platform)));
    #[cfg(not(all(target_vendor = "apple", target_arch = "aarch64")))]
    assert_eq!(s.form, Some(discriminant(&gen_probe::Form::Scalar)));
}

routes! {
    platform_scalar_only_probe(samples: &mut [f32]) -> super::Form {
        scalar: super::platform_scalar_plain;
        platform: super::accelerated;
        entry: super::platform_scalar_entry;
        targets: [Platform, Scalar, Scalar];
    }
}

super::dispatch::dispatch_routes! { @dispatch
    dispatch_probe[const C: usize, I: std::ops::Deref<Target = [f32]>](
        state: &mut super::gen_probe::State<C>,
        input: &[I; C],
    ) -> bool
    => (
        state: &mut super::gen_probe::State<2>,
        input: &[&[f32]; 2],
    ) -> bool {
        simd: super::dispatch_probe_simd;
        scalar: super::dispatch_probe_scalar;
        entry: super::dispatch_probe_entry::<2, &[f32]>;
        targets: [Scalar, Simd, Simd];
    }
}

fn platform_scalar_plain(_: &mut [f32]) -> Form {
    Form::Scalar
}

fn platform_scalar_entry(samples: &mut [f32]) -> Form {
    route!(platform_scalar_only_probe => (samples))
}

fn dispatch_probe_simd<S: Simd, const C: usize, I: std::ops::Deref<Target = [f32]>>(
    _simd: S,
    state: &mut gen_probe::State<C>,
    _input: &[I; C],
) -> bool {
    state.form = Some(discriminant(&gen_probe::Form::Simd));
    false
}

fn dispatch_probe_scalar<const C: usize, I: std::ops::Deref<Target = [f32]>>(
    state: &mut gen_probe::State<C>,
    _input: &[I; C],
) -> bool {
    state.form = Some(discriminant(&gen_probe::Form::Scalar));
    true
}

fn dispatch_probe_entry<const C: usize, I: std::ops::Deref<Target = [f32]>>(
    state: &mut gen_probe::State<C>,
    input: &[I; C],
) -> bool {
    route!(dispatch_probe => (state, input))
}

#[kithara::test]
fn optional_simd_monomorphic_route_selects_platform_or_scalar() {
    let mut samples = [0.25_f32, -0.5, 1.0];
    let form = platform_scalar_entry(&mut samples);
    assert_eq!(platform_scalar_only_probe::selected(), form_name(&form));
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    assert_eq!(form, Form::Platform);
    #[cfg(not(all(target_vendor = "apple", target_arch = "aarch64")))]
    assert_eq!(form, Form::Scalar);
    let names: Vec<_> = platform_scalar_only_probe::routes()
        .map(|(name, _)| name)
        .collect();
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    assert_eq!(names, ["platform", "scalar", "entry"]);
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    assert_eq!(names, ["scalar", "entry"]);
}

#[kithara::test]
fn dispatch_generic_route_executes_selected_cell_and_exposes_routes() {
    let mut state = gen_probe::State::<2> {
        form: None,
        _p: [0.0; 2],
    };
    let a = [1.0_f32, 2.0];
    let b = [3.0_f32, 4.0];
    let input = [&a[..], &b[..]];
    let out = dispatch_probe_entry(&mut state, &input);
    assert_eq!(
        dispatch_probe::selected(),
        if cfg!(all(target_vendor = "apple", target_arch = "aarch64")) {
            "scalar"
        } else {
            "simd"
        }
    );
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    {
        assert!(out);
        assert_eq!(state.form, Some(discriminant(&gen_probe::Form::Scalar)));
    }
    #[cfg(not(all(target_vendor = "apple", target_arch = "aarch64")))]
    {
        assert!(!out);
        assert_eq!(state.form, Some(discriminant(&gen_probe::Form::Simd)));
    }
    let names: Vec<_> = dispatch_probe::routes().map(|(name, _)| name).collect();
    assert_eq!(names, ["simd", "scalar", "entry"]);
}

// Sibling-access witness: a sibling module reaches the crate-private generic invoke directly.
pub(crate) mod gen_bridge {
    pub(crate) fn run_prepared<S: fearless_simd::Simd>(
        prepared: S,
        state: &mut super::gen_probe::State<2>,
    ) -> bool {
        super::prepared_probe::invoke(prepared, state)
    }
}

#[kithara::test]
fn generic_sibling_bridge_reaches_pub_crate_forms() {
    let mut s = gen_probe::State::<2> {
        form: None,
        _p: [0.0; 2],
    };
    let _ = fearless_simd::dispatch!(
        Level::new(),
        simd => gen_bridge::run_prepared(simd, &mut s)
    );
}

super::dispatch::dispatch_routes! { @dispatch
    dispatch_scalar_probe[const C: usize](state: &mut super::DispatchLevelState<C>) -> super::Form
    => (state: &mut super::DispatchLevelState<2>) -> super::Form {
        simd: super::dispatch_level_simd;
        scalar: super::dispatch_level_scalar;
        entry: super::dispatch_scalar_level_entry::<2>;
        targets: [Scalar, Scalar, Scalar];
    }
    dispatch_simd_probe[const C: usize](state: &mut super::DispatchLevelState<C>) -> super::Form
    => (state: &mut super::DispatchLevelState<2>) -> super::Form {
        simd: super::dispatch_level_simd;
        scalar: super::dispatch_level_scalar;
        entry: super::dispatch_simd_level_entry::<2>;
        targets: [Simd, Simd, Simd];
    }
}

pub(crate) struct DispatchLevelState<const C: usize> {
    form: Option<Form>,
}

fn dispatch_level_simd<S: Simd, const C: usize>(
    simd: S,
    state: &mut DispatchLevelState<C>,
) -> Form {
    let level = discriminant(&simd.level());
    state.form = Some(Form::Simd(level));
    Form::Simd(level)
}

fn dispatch_level_scalar<const C: usize>(state: &mut DispatchLevelState<C>) -> Form {
    state.form = Some(Form::Scalar);
    Form::Scalar
}

fn dispatch_scalar_level_entry<const C: usize>(state: &mut DispatchLevelState<C>) -> Form {
    route!(dispatch_scalar_probe => (state))
}

fn dispatch_simd_level_entry<const C: usize>(state: &mut DispatchLevelState<C>) -> Form {
    route!(dispatch_simd_probe => (state))
}

#[kithara::test]
fn dispatch_routes_execute_exact_scalar_and_native_simd_levels() {
    let mut s = DispatchLevelState::<2> { form: None };
    let out = dispatch_scalar_level_entry(&mut s);
    assert_eq!(out, Form::Scalar);
    assert_eq!(s.form, Some(Form::Scalar));
    assert_eq!(dispatch_scalar_probe::selected(), "scalar");
    let (_, scalar_entry) = dispatch_scalar_probe::routes()
        .find(|(name, _)| *name == "entry")
        .expect("scalar probe entry");
    let mut s = DispatchLevelState::<2> { form: None };
    assert_eq!(scalar_entry(&mut s), Form::Scalar);
    assert_eq!(s.form, Some(Form::Scalar));

    let mut s = DispatchLevelState::<2> { form: None };
    let out = dispatch_simd_level_entry(&mut s);
    let expected = Form::Simd(discriminant(&Level::new()));
    assert_eq!(out, expected);
    assert_eq!(s.form, Some(expected));
    assert_eq!(dispatch_simd_probe::selected(), "simd");
    let (_, simd_entry) = dispatch_simd_probe::routes()
        .find(|(name, _)| *name == "entry")
        .expect("simd probe entry");
    let mut s = DispatchLevelState::<2> { form: None };
    let expected = Form::Simd(discriminant(&Level::new()));
    assert_eq!(simd_entry(&mut s), expected);
    assert_eq!(s.form, Some(expected));
}

trait ProbeTarget {
    const FORM: &'static str;
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) struct ProbePlatform;

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl ProbeTarget for ProbePlatform {
    const FORM: &'static str = "platform";
}

pub(crate) struct ProbeSimd;

impl ProbeTarget for ProbeSimd {
    const FORM: &'static str = "simd";
}

pub(crate) struct StatefulProbeRunner {
    executed: Option<&'static str>,
}

impl StatefulProbeRunner {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn run_platform(&mut self) -> &'static str {
        self.executed = Some("platform");
        "platform"
    }

    fn run_simd(&mut self) -> &'static str {
        self.executed = Some("simd");
        "simd"
    }

    fn run_simd_entry(&mut self) -> &'static str {
        let form = stateful_simd_probe::Target::FORM;
        self.executed = Some(form);
        form
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn run_platform_entry(&mut self) -> &'static str {
        let form = stateful_platform_probe::Target::FORM;
        self.executed = Some(form);
        form
    }
}

super::stateful::type_routes! {
    stateful_simd_probe {
        type Target {
            platform: super::ProbePlatform;
            simd: super::ProbeSimd;
        }
        runner: super::StatefulProbeRunner;
        kernel: fn(&mut super::StatefulProbeRunner) -> &'static str;
        platform_run: super::StatefulProbeRunner::run_platform;
        simd_run: super::StatefulProbeRunner::run_simd;
        simd_on_apple: true;
        entry: super::StatefulProbeRunner::run_simd_entry;
        targets: [Simd, Simd, Simd];
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
super::stateful::type_routes! {
    stateful_platform_probe {
        type Target {
            platform: super::ProbePlatform;
            simd: super::ProbeSimd;
        }
        runner: super::StatefulProbeRunner;
        kernel: fn(&mut super::StatefulProbeRunner) -> &'static str;
        platform_run: super::StatefulProbeRunner::run_platform;
        simd_run: super::StatefulProbeRunner::run_simd;
        simd_on_apple: false;
        entry: super::StatefulProbeRunner::run_platform_entry;
        targets: [Platform, Simd, Simd];
    }
}

#[kithara::test]
fn stateful_type_routes_resolve_target_alias_and_expose_selected() {
    let mut runner = stateful_simd_probe::Runner { executed: None };
    assert_eq!(stateful_simd_probe::Target::FORM, "simd");
    assert_eq!(stateful_simd_probe::selected(), "simd");
    let routes: Vec<_> = stateful_simd_probe::routes().collect();
    assert_eq!(
        routes.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        if cfg!(any(target_os = "macos", target_os = "ios")) {
            vec!["platform", "simd", "entry"]
        } else {
            vec!["simd", "entry"]
        }
    );
    let (_, entry) = routes
        .iter()
        .find(|(name, _)| *name == "entry")
        .copied()
        .expect("entry row");
    assert_eq!(entry(&mut runner), "simd");
    assert_eq!(runner.executed, Some("simd"));
    let (_, selected_fn) = routes
        .iter()
        .find(|(name, _)| *name == stateful_simd_probe::selected())
        .copied()
        .expect("selected row");
    assert_eq!(selected_fn(&mut runner), "simd");

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let mut platform_runner = stateful_platform_probe::Runner { executed: None };
        assert_eq!(stateful_platform_probe::Target::FORM, "platform");
        assert_eq!(stateful_platform_probe::selected(), "platform");
        let routes: Vec<_> = stateful_platform_probe::routes().collect();
        assert_eq!(
            routes.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            ["platform", "entry"]
        );
        let (_, entry) = routes
            .iter()
            .find(|(name, _)| *name == "entry")
            .copied()
            .expect("entry row");
        assert_eq!(entry(&mut platform_runner), "platform");
        assert_eq!(platform_runner.executed, Some("platform"));
    }
}

fn assert_table_kernel_contract(name: &str, selected: &str, names: &[&str]) {
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "{name} duplicate route names");
    assert!(
        matches!(selected, "platform" | "simd" | "scalar"),
        "{name} invalid selected {selected}"
    );
    assert!(
        unique.contains(selected),
        "{name} missing selected route {selected} in {names:?}"
    );
    assert!(
        unique.contains("entry"),
        "{name} missing entry in {names:?}"
    );
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        assert_ne!(selected, "platform", "{name}");
        assert!(!unique.contains("platform"), "{name}");
    }
}

macro_rules! check_table_kernels {
    ($($name:ident),+ $(,)?) => {
        for (name, selected, names) in [$(
            (
                stringify!($name),
                super::table::$name::selected(),
                super::table::$name::routes()
                    .map(|(route, _)| route)
                    .collect::<Vec<_>>(),
            ),
        )+] {
            assert_table_kernel_contract(name, selected, &names);
        }
    };
}

#[kithara::test]
fn every_table_kernel_declares_valid_selected_route_and_entry() {
    check_table_kernels!(
        layout_interleave,
        layout_deinterleave_major,
        layout_downmix,
        ramp,
        div,
        mul_add,
        delay_blend,
        delay_read_modulated,
        delay_diffuse,
        ratio_ramp,
        parameter_hold,
        parameter_linear,
        parameter_cubic,
        crossover,
        sanitize,
        scale_in_place,
        crossfade_linear,
        multiply_squared_in_place,
        last_loud,
        fade_gains,
        attack_release,
        one_pole_low_pass,
        all_finite,
        sum_squares,
        affine,
        sub,
        scale_add,
        add,
        multiply_in_place,
        narrow_f64,
        svf_gains,
        sine_f64,
        interpolate,
        first_quiet,
        biquad_window,
        fir_begin_block,
        fir_process,
        fir_magnitude,
        svf_fixed,
        svf_process,
        layout_deinterleave,
        biquad_cascade,
        cascade_process,
    );

    #[cfg(feature = "spectrum")]
    check_table_kernels!(prediction_difference, correlate, multiply, fft_dft);

    assert_eq!(
        super::table::ratio_ramp::selected(),
        if cfg!(all(target_vendor = "apple", target_arch = "aarch64")) {
            "scalar"
        } else {
            "simd"
        }
    );

    #[cfg(feature = "routes")]
    {
        assert_eq!(
            crate::routes::ratio_ramp::selected(),
            super::table::ratio_ramp::selected()
        );
        assert_eq!(
            crate::routes::svf_fixed::selected(),
            super::table::svf_fixed::selected()
        );
        assert_eq!(
            crate::routes::biquad_cascade::selected(),
            super::table::biquad_cascade::selected()
        );
        assert_eq!(
            crate::routes::cascade_process::selected(),
            super::table::cascade_process::selected()
        );
    }
    #[cfg(all(feature = "routes", feature = "spectrum"))]
    assert_eq!(
        crate::routes::fft_dft::selected(),
        super::table::fft_dft::selected()
    );
}

/// The cells a benchmark table bound, each written as the three columns
/// `routes!` declares: Apple aarch64, `x86_64`, other.
///
/// The `x86_64` column of every row is the Linux CI host table. The other two
/// restate the cells as declared, until a table from their host binds them.
/// Apple aarch64 for `ratio_ramp` stays restated (not Mac-CI-bound); Task 2.3
/// Mac timing and Task 3.2 remaining cells stay open.
#[kithara::test]
fn measured_cells_select_their_route_on_the_target() {
    macro_rules! check_measured_cells {
        ($($name:ident => [$apple:ident, $x86:ident, $other:ident]),+ $(,)?) => {
            $(
                assert_eq!(
                    super::table::$name::selected(),
                    super::mechanism::Route::for_target(
                        super::mechanism::Route::$apple,
                        super::mechanism::Route::$x86,
                        super::mechanism::Route::$other,
                    )
                    .name(),
                    stringify!($name),
                );
            )+
        };
    }
    check_measured_cells!(
        crossover => [Simd, Scalar, Simd],
        // x86_64 from Linux deep-bench (#1338); Apple restated as declared.
        ratio_ramp => [Scalar, Simd, Simd],
    );
}
