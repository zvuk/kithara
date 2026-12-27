use std::num::NonZeroUsize;

use kithara_sample::{Sample, SamplePolicy};

use super::{Kernel, PcmError, Route, Store, run};

macro_rules! operations {
    ($(#[doc = $doc:literal] $name:ident($($arg:ident: $ty:ty),+) => $kernel:ident($($value:expr),+)),+ $(,)?) => {
        $(
            #[doc = $doc]
            /// # Errors
            /// Rejects invalid inputs, bounds or output policy before writes.
            pub fn $name<T: Kernel, P: SamplePolicy<T>>(
                $($arg: $ty,)+ store: Store,
            ) -> Result<usize, PcmError> {
                run::$kernel($($value,)+ store, Route::Default).map(|(count, _)| count)
            }
        )+

        /// Candidate controls for the route promotion gate.
        #[cfg(any(test, feature = "routes"))]
        pub mod routes {
            use super::{Kernel, NonZeroUsize, PcmError, Route, Sample, SamplePolicy, Store, run};
            use crate::pcm::RouteMeta;

            $(
                #[doc = $doc]
                /// # Errors
                /// Rejects invalid inputs, bounds, policy or unavailable routes before writes.
                pub fn $name<T: Kernel, P: SamplePolicy<T>>(
                    $($arg: $ty,)+ store: Store, route: Route,
                ) -> Result<(usize, RouteMeta), PcmError> {
                    run::$kernel($($value,)+ store, route)
                }
            )+
        }
    };
}

operations! {
    /// Scale samples in place.
    scale_in_place(samples: &mut [Sample<T, P>], gain: T::Gain) => scale_kernel(samples, gain),
    /// Add equal-length input into the accumulator.
    add(input: &[Sample<T, P>], acc: &mut [Sample<T, P>]) => accumulate(input, acc, None),
    /// Add scaled input into the equal-length accumulator.
    scale_add(input: &[Sample<T, P>], gain: T::Gain, acc: &mut [Sample<T, P>])
        => accumulate(input, acc, Some(gain)),
    /// Average complete frames. Floats sum in channel order, then multiply by the reciprocal.
    downmix(input: &[Sample<T, P>], channels: NonZeroUsize, output: &mut [Sample<T, P>])
        => downmix_kernel(input, channels, output),
}
