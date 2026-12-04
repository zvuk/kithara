use super::mechanism::routes;

macro_rules! vector_routes {
    ($($mode:tt)*) => {
        $crate::backend::route::mechanism::routes! { $($mode)*
            layout_interleave(source: kithara_signal::PlanarView<'_>, output: &mut [f32]) -> usize {
                simd: crate::backend::layout::simd::interleave_kernel;
                scalar: crate::backend::layout::scalar::interleave;
                platform: crate::backend::layout::platform::interleave;
                entry: crate::backend::layout::interleave;
                targets: [Platform, Scalar, Simd];
            }
            layout_deinterleave_major(input: &[f32], channels: std::num::NonZeroUsize, output: &mut [f32], stride: std::num::NonZeroUsize, range: std::ops::Range<usize>) -> usize {
                simd: crate::backend::layout::api::major_kernel;
                scalar: crate::backend::layout::api::major_scalar;
                platform: crate::backend::layout::platform::major;
                entry: crate::backend::layout::major;
                targets: [Platform, Scalar, Simd];
            }
            layout_downmix(input: &[f32], channels: std::num::NonZeroUsize, output: &mut [f32]) -> usize {
                simd: crate::backend::layout::simd::downmix_kernel;
                scalar: crate::backend::layout::scalar::downmix;
                platform: crate::backend::layout::platform::downmix;
                entry: crate::backend::layout::downmix;
                targets: [Simd, Simd, Simd];
            }
            ramp(output: &mut [f32], start: f32, step: f32) -> usize {
                simd: crate::backend::simd::ramp_kernel;
                entry: crate::ramp;
                targets: [Simd, Simd, Simd];
            }
            div(samples: &mut [f32], divisor: f32) -> usize {
                simd: crate::backend::simd::div_kernel;
                entry: crate::div;
                targets: [Simd, Simd, Simd];
            }
            mul_add(x: &[f32], y: &[f32], acc: &mut [f32]) -> usize {
                simd: crate::backend::simd::mul_add_kernel;
                entry: crate::mul_add;
                targets: [Simd, Simd, Simd];
            }
            delay_blend(newer: &[f32], older: &[f32], fraction: f32, output: &mut [f32]) -> usize {
                simd: crate::backend::delay::blend_kernel;
                scalar: crate::backend::delay::blend_scalar;
                entry: crate::backend::delay::api::blend;
                targets: [Scalar, Simd, Simd];
            }
            delay_diffuse(samples: &mut [f32], history: &[f32], gain: f32, writes: &mut [f32]) -> usize {
                simd: crate::backend::delay::diffuse_kernel;
                scalar: crate::backend::delay::diffuse_scalar;
                entry: crate::backend::delay::diffuse;
                targets: [Scalar, Simd, Simd];
            }
            ratio_ramp(output: &mut [f64], first: u64, divisor: std::num::NonZeroU64) -> usize {
                simd: crate::backend::curve::ratio::ratio_kernel;
                scalar: crate::backend::curve::ratio::ratio_scalar;
                entry: crate::ratio_ramp;
                targets: [Scalar, Simd, Simd];
            }
            parameter_hold(positions: &mut [f64], endpoints: [f64; 2]) -> () {
                simd: crate::backend::curve::parameter::hold_kernel;
                entry: crate::backend::curve::parameter::hold;
                targets: [Simd, Simd, Simd];
            }
            parameter_linear(positions: &mut [f64], endpoints: [f64; 2]) -> () {
                simd: crate::backend::curve::parameter::linear_kernel;
                entry: crate::backend::curve::parameter::linear;
                targets: [Simd, Simd, Simd];
            }
            crossover(
                filter: &mut crate::filter::Crossover,
                input: &[&[f32]],
                bands: &mut [&mut [f32]],
            ) -> usize {
                simd: crate::filter::Crossover::split_simd;
                scalar: crate::filter::Crossover::split_scalar;
                entry: crate::filter::Crossover::split;
                targets: [Simd, Simd, Simd];
            }
        }
    };
}

vector_routes!();

#[cfg(feature = "routes")]
pub mod measured {
    vector_routes!(@public);
}

routes! { @export
    svf_pair[S: fearless_simd::Simd](
        simd: S,
        samples: &mut [Option<&mut f32>],
        state1: &mut [f64],
        state2: &mut [f64],
        coefficients: [f64; 3],
        damping: f64,
        response: crate::filter::Response,
    ) -> bool {
        simd: crate::backend::svf::step_pair;
        scalar: crate::backend::svf::step_pair_scalar;
        entry: crate::backend::svf::step_pair;
        targets: [Scalar, Simd, Simd];
    }
}

routes! { @export
    layout_deinterleave['input, 'output, I: ExactSizeIterator<Item = &'output mut [f32]>](
        job: crate::backend::layout::Split<'input, I>,
    ) -> usize {
        simd: crate::backend::layout::api::split_native;
        scalar: crate::backend::layout::scalar::split;
        platform: crate::backend::layout::platform::split;
        entry: crate::backend::layout::api::split_prepared;
        targets: [Platform, Scalar, Simd];
    }
}
