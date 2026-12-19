#[derive(Clone, Copy, Debug)]
pub(crate) enum Route {
    Platform,
    Simd,
    Scalar,
}

impl Route {
    pub(super) const fn for_apple_os(apple: Self, x86: Self, other: Self) -> Self {
        if cfg!(any(target_os = "macos", target_os = "ios")) {
            apple
        } else if cfg!(target_arch = "x86_64") {
            x86
        } else {
            other
        }
    }

    pub(super) const fn for_target(apple: Self, x86: Self, other: Self) -> Self {
        if cfg!(all(target_vendor = "apple", target_arch = "aarch64")) {
            apple
        } else if cfg!(target_arch = "x86_64") {
            x86
        } else {
            other
        }
    }

    pub(super) const fn form_available(
        self,
        has_platform: bool,
        has_simd: bool,
        has_scalar: bool,
    ) -> bool {
        match self {
            Self::Platform => has_platform && cfg!(any(target_os = "macos", target_os = "ios")),
            Self::Simd => has_simd,
            Self::Scalar => has_scalar,
        }
    }

    #[cfg(any(test, feature = "routes"))]
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Platform => "platform",
            Self::Simd => "simd",
            Self::Scalar => "scalar",
        }
    }

    pub(super) const fn select<F: Copy>(self, mut forms: &[(Self, Option<F>)]) -> Option<F> {
        while let Some((&(route, form), remaining)) = forms.split_first() {
            if matches!(
                (self, route),
                (Self::Platform, Self::Platform)
                    | (Self::Simd, Self::Simd)
                    | (Self::Scalar, Self::Scalar)
            ) {
                return form;
            }
            forms = remaining;
        }
        None
    }
}

macro_rules! route {
    ($($name:ident)::+ => ($($argument:expr),* $(,)?)) => {
        $($name)::+::invoke($($argument),*)
    };
}

macro_rules! dispatch_simd {
    ($kernel:path $(, $argument:expr)* $(,)?) => {{
        let level = fearless_simd::Level::new();
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        if let Some(neon) = level.as_neon() {
            return $kernel(neon $(, $argument)*);
        }
        fearless_simd::dispatch!(level, simd => $kernel(simd $(, $argument)*))
    }};
}

macro_rules! routes {
    (@export $($name:ident[$($generic:tt)+]($($argument:ident: $ty:ty),* $(,)?) -> $result:ty {
        simd: $simd:path;
        scalar: $scalar:path;
        $(platform: $platform:path;)?
        entry: $entry:path;
        targets: [$apple:ident, $x86:ident, $other:ident];
    })+) => {
        $( $crate::backend::route::mechanism::routes! { @generic $name[$($generic)+]($($argument: $ty),*) -> $result {
            simd: $simd; scalar: $scalar; $(platform: $platform;)? entry: $entry; targets: [$apple, $x86, $other];
        } } )+
    };
    (@export $($declarations:tt)+) => {
        $crate::backend::route::mechanism::routes! { $($declarations)+ }
        #[cfg(feature = "routes")]
        pub mod measured {
            $crate::backend::route::mechanism::routes! { @public $($declarations)+ }
        }
    };
    (@public $($name:ident($($argument:ident: $ty:ty),* $(,)?) -> $result:ty {
        $(simd: $simd:path;)?
        $(scalar: $scalar:path;)?
        $(platform: $platform:path;)?
        entry: $entry:expr;
        targets: [$apple:ident, $x86:ident, $other:ident];
    })+) => {
        $crate::backend::route::dispatch::route_measured_public! { $($name),+ }
    };
    (@public $($name:ident[$($generic:tt)+]($($argument:ident: $ty:ty),* $(,)?) -> $result:ty {
        simd: $simd:path;
        scalar: $scalar:path;
        $(platform: $platform:path;)?
        entry: $entry:path;
        targets: [$apple:ident, $x86:ident, $other:ident];
    })+) => {};
    (@generic $name:ident[$($generic:tt)+]($($argument:ident: $ty:ty),* $(,)?) -> $result:ty {
        simd: $simd:path; scalar: $scalar:path; $(platform: $platform:path;)? entry: $entry:path; targets: [$apple:ident, $x86:ident, $other:ident];
    }) => {
        #[doc = concat!("Execution forms for `", stringify!($name), "`.")]
        pub(crate) mod $name {
            use $crate::backend::route::Route;

            const ROUTE: Route = Route::for_target(Route::$apple, Route::$x86, Route::$other);

            // Unavailable selected cells fail const evaluation, before audio processing (== mono).
            const CHECK: () = {
                let available = $crate::backend::route::mechanism::routes!(
                    @check_form ($($platform)?) ; (simd) ; (scalar)
                );
                assert!(available, "selected kernel form is unavailable on this target");
            };

            #[inline(always)]
            pub(crate) fn invoke<$($generic)+>($($argument: $ty),*) -> $result {
                let () = CHECK;
                $crate::backend::route::mechanism::routes!(
                    @dispatch_form ($($argument: $ty),*) ; $simd ; $scalar ; $($platform)?
                )
            }
        }
    };
    (@check_form ($($platform:path)?) ; ($($simd:ident)?) ; ($($scalar:tt)?)) => {{
        let has_platform = false $(|| { let _ = stringify!($platform); true })?;
        let has_simd = false $(|| { let _ = stringify!($simd); true })?;
        let has_scalar = false $(|| { let _ = stringify!($scalar); true })?;
        ROUTE.form_available(has_platform, has_simd, has_scalar)
    }};
    (@dispatch_form ($($argument:ident: $ty:ty),*) ; $simd:path ; $scalar:path ; $platform:path) => {{
        $crate::backend::route::dispatch::dispatch_platform_first!(
            ROUTE,
            $platform,
            $($argument),*
        );
        if let Route::Simd = ROUTE {
            $simd($($argument),*)
        } else {
            $scalar($($argument),*)
        }
    }};
    (@dispatch_form ($($argument:ident: $ty:ty),*) ; $simd:path ; $scalar:path ;) => {{
        if let Route::Simd = ROUTE {
            $simd($($argument),*)
        } else {
            $scalar($($argument),*)
        }
    }};
    ($($name:ident($($argument:ident: $ty:ty),* $(,)?) -> $result:ty {
        $(simd: $simd:path;)?
        $(scalar: $scalar:path;)?
        $(platform: $platform:path;)?
        entry: $entry:expr;
        targets: [$apple:ident, $x86:ident, $other:ident];
    })+) => {$(
        #[doc = concat!("Execution forms for `", stringify!($name), "`.")]
        pub(crate) mod $name {
            use $crate::backend::route::Route;

            pub(crate) type Kernel = fn($($ty),*) -> $result;

            const ROUTE: Route = Route::for_target(Route::$apple, Route::$x86, Route::$other);

            const FORMS: &[(Route, Option<Kernel>)] = &[
                (Route::Platform, $crate::backend::route::mechanism::routes!(@platform $($platform)?)),
                (
                    Route::Simd,
                    $crate::backend::route::mechanism::routes!(
                        @simd_form ($($argument: $ty),*) -> $result ; $($simd)?
                    ),
                ),
                (Route::Scalar, $crate::backend::route::mechanism::routes!(@optional $($scalar)?)),
            ];
            // Invalid cells fail const evaluation, before audio processing.
            const SELECTED: Kernel = ROUTE.select(FORMS).expect("selected kernel form is unavailable on this target");

            #[inline(always)]
            pub(crate) fn invoke($($argument: $ty),*) -> $result {
                SELECTED($($argument),*)
            }

            $crate::backend::route::dispatch::if_routes! {
                pub(crate) const fn selected() -> &'static str {
                    ROUTE.name()
                }

                pub(crate) fn routes() -> impl Iterator<Item = (&'static str, Kernel)> {
                    FORMS
                        .iter()
                        .filter_map(|&(route, form)| form.map(|kernel| (route.name(), kernel)))
                        .chain([("entry", ($entry) as Kernel)])
                }
            }
        }
    )+};
    (@simd_form ($($argument:ident: $ty:ty),*) -> $result:ty ; $simd:path) => {{
        #[inline(always)]
        fn simd($($argument: $ty),*) -> $result {
            $crate::backend::route::mechanism::dispatch_simd!($simd $(, $argument)*)
        }
        Some(simd)
    }};
    (@simd_form ($($argument:ident: $ty:ty),*) -> $result:ty ;) => { None };
    (@optional $form:path) => { Some($form) };
    (@optional) => { None };
    (@platform $form:path) => {
        $crate::backend::route::dispatch::if_apple_expr!(Some($form), None)
    };
    (@platform) => { None };
}

/// `true` when `Level::new` selected a non-fallback SIMD backend.
#[must_use]
pub(crate) fn simd_native() -> bool {
    !fearless_simd::Level::new().is_fallback()
}

/// SIMD target name for route metadata, or `none` on the fallback level.
#[must_use]
pub(crate) fn simd_target() -> &'static str {
    let level = fearless_simd::Level::new();
    #[cfg(target_arch = "aarch64")]
    if level.as_neon().is_some() {
        return "neon";
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if level.as_avx512().is_some() {
            return "avx512";
        }
        if level.as_avx2().is_some() {
            return "avx2";
        }
        if level.as_sse4_2().is_some() {
            return "sse4.2";
        }
        if level.as_sse2().is_some() {
            return "sse2";
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    if level.as_wasm_simd128().is_some() {
        return "wasm-simd128";
    }
    let _ = level;
    "none"
}

pub(crate) use dispatch_simd;
pub(crate) use route;
pub(super) use routes;
