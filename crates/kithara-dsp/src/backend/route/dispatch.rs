macro_rules! if_apple_expr {
    ($apple:expr, $other:expr) => {{
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            $apple
        }
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        {
            $other
        }
    }};
}

macro_rules! if_routes {
    ($($item:item)*) => {
        $(
            #[cfg(any(test, feature = "routes"))]
            $item
        )*
    };
}

macro_rules! dispatch_platform_first {
    ($route:ident, $platform:path, $($argument:ident),* $(,)?) => {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        if let Route::Platform = $route {
            return $platform($($argument),*);
        }
    };
}

#[cfg(feature = "routes")]
macro_rules! route_measured_public {
    ($($name:ident),+ $(,)?) => {$(
        #[doc = concat!("Execution forms for `", stringify!($name), "`.")]
        pub mod $name {
            /// Function signature shared by this kernel's measured forms.
            pub type Kernel = $crate::backend::route::table::$name::Kernel;

            /// Route selected for this target by the route table.
            #[must_use]
            pub const fn selected() -> &'static str {
                $crate::backend::route::table::$name::selected()
            }

            /// Enumerate available forms and the public entry without allocation.
            pub fn routes() -> impl Iterator<Item = (&'static str, Kernel)> {
                $crate::backend::route::table::$name::routes()
            }
        }
    )+};
}

macro_rules! dispatch_routes {
    (@public $($name:ident[$($generic:tt)+]($($argument:ident: $ty:ty),* $(,)?) -> $result:ty
    $(where [$($where:tt)+])?
    => ($($m_arg:ident: $m_ty:ty),* $(,)?) -> $m_ret:ty {
        simd: $simd:path;
        $(scalar: $scalar:path;)?
        $(platform: $platform:path;)?
        entry: $entry:expr;
        targets: [$apple:ident, $x86:ident, $other:ident];
    })+) => {
        $crate::backend::route::dispatch::route_measured_public! { $($name),+ }
    };
    (@dispatch $($name:ident[$($generic:tt)+]($($argument:ident: $ty:ty),* $(,)?) -> $result:ty
    $(where [$($where:tt)+])?
    => ($($m_arg:ident: $m_ty:ty),* $(,)?) -> $m_ret:ty {
        simd: $simd:path;
        $(scalar: $scalar:path;)?
        $(platform: $platform:path;)?
        entry: $entry:expr;
        targets: [$apple:ident, $x86:ident, $other:ident];
    })+) => {$(
        #[doc = concat!("Execution forms for `", stringify!($name), "`.")]
        pub(crate) mod $name {
            use $crate::backend::route::Route;

            const ROUTE: Route = Route::for_target(Route::$apple, Route::$x86, Route::$other);

            const _: () = {
                let available = $crate::backend::route::mechanism::routes!(
                    @check_form ($($platform)?) ; (simd) ; ($($scalar)?)
                );
                assert!(available, "selected kernel form is unavailable on this target");
            };

            #[inline(always)]
            pub(crate) fn invoke<$($generic)+>($($argument: $ty),*) -> $result
            $(where $($where)+)?
            {
                $crate::backend::route::dispatch::dispatch_routes!(
                    @invoke ($($argument),*) ; $simd ; ($($scalar)?) ; ($($platform)?)
                )
            }

            $crate::backend::route::dispatch::if_routes! {
                pub(crate) const fn selected() -> &'static str {
                    ROUTE.name()
                }

                pub(crate) type Kernel = fn($($m_ty),*) -> $m_ret;

                pub(crate) fn routes() -> impl Iterator<Item = (&'static str, Kernel)> {
                    fn simd_fn($($m_arg: $m_ty),*) -> $m_ret {
                        $crate::backend::route::mechanism::dispatch_simd!($simd $(, $m_arg)*)
                    }
                    fn entry_fn($($m_arg: $m_ty),*) -> $m_ret {
                        let entry = $entry;
                        entry($($m_arg),*)
                    }
                    let forms: &[(Route, Option<Kernel>)] = &[
                        (
                            Route::Platform,
                            $crate::backend::route::dispatch::dispatch_routes!(
                                @platform ($($m_arg: $m_ty),*) -> $m_ret ; $($platform)?
                            ),
                        ),
                        (Route::Simd, Some(simd_fn as Kernel)),
                        (
                            Route::Scalar,
                            $crate::backend::route::dispatch::dispatch_routes!(
                                @scalar ($($m_arg: $m_ty),*) -> $m_ret ; $($scalar)?
                            ),
                        ),
                    ];
                    forms
                        .iter()
                        .filter_map(|&(route, form)| form.map(|kernel| (route.name(), kernel)))
                        .chain([("entry", entry_fn as Kernel)])
                }
            }
        }
    )+};
    (@invoke ($($argument:ident),*) ; $simd:path ; ($($scalar:path)?) ; ($platform:path)) => {{
        $crate::backend::route::dispatch::dispatch_platform_first!(
            ROUTE,
            $platform,
            $($argument),*
        );
        $crate::backend::route::dispatch::dispatch_routes!(
            @invoke_scalar ($($argument),*) ; $simd ; ($($scalar)?)
        )
    }};
    (@invoke ($($argument:ident),*) ; $simd:path ; ($($scalar:path)?) ; ()) => {{
        $crate::backend::route::dispatch::dispatch_routes!(
            @invoke_scalar ($($argument),*) ; $simd ; ($($scalar)?)
        )
    }};
    (@invoke_scalar ($($argument:ident),*) ; $simd:path ; ($scalar:path)) => {{
        if let Route::Scalar = ROUTE {
            return $scalar($($argument),*);
        }
        $crate::backend::route::mechanism::dispatch_simd!($simd $(, $argument)*)
    }};
    (@invoke_scalar ($($argument:ident),*) ; $simd:path ; ()) => {{
        $crate::backend::route::mechanism::dispatch_simd!($simd $(, $argument)*)
    }};
    (@platform ($($m_arg:ident: $m_ty:ty),*) -> $m_ret:ty ; $platform:path) => {
        $crate::backend::route::dispatch::if_apple_expr!(
            {
                fn platform_fn($($m_arg: $m_ty),*) -> $m_ret {
                    $platform($($m_arg),*)
                }
                Some(platform_fn as Kernel)
            },
            None
        )
    };
    (@platform ($($m_arg:ident: $m_ty:ty),*) -> $m_ret:ty ;) => { None };
    (@scalar ($($m_arg:ident: $m_ty:ty),*) -> $m_ret:ty ; $scalar:path) => {{
        fn scalar_fn($($m_arg: $m_ty),*) -> $m_ret {
            $scalar($($m_arg),*)
        }
        Some(scalar_fn as Kernel)
    }};
    (@scalar ($($m_arg:ident: $m_ty:ty),*) -> $m_ret:ty ;) => { None };
}

pub(crate) use dispatch_platform_first;
pub(crate) use dispatch_routes;
pub(crate) use if_apple_expr;
pub(crate) use if_routes;
#[cfg(feature = "routes")]
pub(crate) use route_measured_public;
