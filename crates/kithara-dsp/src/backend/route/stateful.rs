macro_rules! type_routes {
    (@public $($name:ident {
        $(type $ty_name:ident {
            platform: $plat_ty:ty;
            simd: $simd_ty:ty;
        })+
        runner: $runner:path;
        kernel: $kernel_ty:ty;
        platform_run: $plat_run:path;
        simd_run: $simd_run:path;
        simd_on_apple: $simd_apple:ident;
        entry: $entry_run:path;
        targets: [$apple:ident, $x86:ident, $other:ident];
    })+) => {$(
        #[doc = concat!("Execution forms for `", stringify!($name), "`.")]
        pub mod $name {
            /// Prepared harness type shared by this stateful backend's forms.
            pub type Runner = $crate::backend::route::table::$name::Runner;
            /// Function signature shared by this backend's measured forms.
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
    ($($name:ident {
        $(type $ty_name:ident {
            platform: $plat_ty:ty;
            simd: $simd_ty:ty;
        })+
        runner: $runner:path;
        kernel: $kernel_ty:ty;
        platform_run: $plat_run:path;
        simd_run: $simd_run:path;
        simd_on_apple: $simd_apple:ident;
        entry: $entry_run:path;
        targets: [$apple:ident, $x86:ident, $other:ident];
    })+) => {$(
        #[doc = concat!("Stateful backend selection for `", stringify!($name), "`.")]
        pub(crate) mod $name {
            use $crate::backend::route::Route;

            const ROUTE: Route = Route::for_apple_os(Route::$apple, Route::$x86, Route::$other);

            const _: () = {
                let has_simd = !cfg!(any(target_os = "macos", target_os = "ios"))
                    || $crate::backend::route::stateful::type_routes!(@bool $simd_apple);
                let available = ROUTE.form_available(true, has_simd, false);
                assert!(available, "selected stateful backend is unavailable on this target");
            };

            $(
                $crate::backend::route::stateful::type_routes!(@pick_apple $ty_name ; $plat_ty ; $simd_ty ; [$apple, $x86, $other]);
                $crate::backend::route::stateful::type_routes!(@pick_other $ty_name ; $simd_ty);
            )+

            $crate::backend::route::dispatch::if_routes! {
                pub(crate) const fn selected() -> &'static str {
                    ROUTE.name()
                }

                pub(crate) type Runner = $runner;
                pub(crate) type Kernel = $kernel_ty;

                pub(crate) fn routes() -> impl Iterator<Item = (&'static str, Kernel)> {
                    let forms: &[(Route, Option<Kernel>)] = &[
                        (
                            Route::Platform,
                            $crate::backend::route::dispatch::if_apple_expr!(
                                Some($plat_run as Kernel),
                                None
                            ),
                        ),
                        (
                            Route::Simd,
                            $crate::backend::route::stateful::type_routes!(@simd_fn $simd_apple ; $simd_run),
                        ),
                    ];
                    forms
                        .iter()
                        .filter_map(|&(route, form)| form.map(|kernel| (route.name(), kernel)))
                        .chain([("entry", $entry_run as Kernel)])
                }
            }
        }
    )+};
    (@bool true) => { true };
    (@bool false) => { false };
    (@pick_apple $ty_name:ident ; $plat_ty:ty ; $simd_ty:ty ; [Platform, $x86:ident, $other:ident]) => {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        pub(crate) type $ty_name = $plat_ty;
    };
    (@pick_apple $ty_name:ident ; $plat_ty:ty ; $simd_ty:ty ; [$any:ident, $x86:ident, $other:ident]) => {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        pub(crate) type $ty_name = $simd_ty;
    };
    (@pick_other $ty_name:ident ; $simd_ty:ty) => {
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        pub(crate) type $ty_name = $simd_ty;
    };
    (@simd_fn true ; $simd_run:path) => { Some($simd_run as Kernel) };
    (@simd_fn false ; $simd_run:path) => {
        $crate::backend::route::dispatch::if_apple_expr!(None, Some($simd_run as Kernel))
    };
}

pub(crate) use type_routes;
