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
            pcm16le_to_f32(bytes: &[u8], output: &mut [f32]) -> usize {
                simd: crate::backend::conversion::decode_kernel;
                scalar: crate::backend::conversion::decode_scalar;
                entry: crate::pcm16le_to_f32;
                targets: [Simd, Simd, Simd];
            }
            f32_to_pcm16(input: &[f32], output: &mut [i16]) -> usize {
                simd: crate::backend::conversion::encode_kernel;
                scalar: crate::backend::conversion::encode_scalar;
                entry: crate::f32_to_pcm16;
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
            delay_read_modulated(plane: &[f32], cursor: usize, delays: &[f64], output: &mut [f32]) -> usize {
                simd: crate::backend::delay::read_modulated_kernel;
                scalar: crate::backend::delay::read_modulated_scalar;
                entry: |plane: &[f32], cursor, delays: &[f64], output: &mut [f32]| {
                    crate::backend::delay::api::read_modulated(plane, plane.len(), cursor, delays, output)
                };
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
            rate_ramp_positions(ramp: crate::interp::RateRamp, start: f64, end: f64, output: &mut [f32]) -> usize {
                simd: crate::backend::curve::ramp::positions_kernel;
                scalar: crate::backend::curve::ramp::positions_scalar;
                entry: crate::interp::RateRamp::positions;
                targets: [Simd, Simd, Simd];
            }
            parameter_hold(positions: &mut [f64], endpoints: [f64; 2]) -> () {
                simd: crate::backend::curve::parameter::hold_kernel;
                scalar: crate::backend::curve::parameter::hold_scalar;
                entry: crate::backend::curve::parameter::hold;
                targets: [Simd, Simd, Simd];
            }
            parameter_linear(positions: &mut [f64], endpoints: [f64; 2]) -> () {
                simd: crate::backend::curve::parameter::linear_kernel;
                scalar: crate::backend::curve::parameter::linear_scalar;
                entry: crate::backend::curve::parameter::linear;
                targets: [Simd, Simd, Simd];
            }
            parameter_cubic(positions: &mut [f64], endpoints: [f64; 2], first: f64, second: f64) -> () {
                simd: crate::backend::curve::parameter::cubic_kernel;
                scalar: crate::backend::curve::parameter::cubic_scalar;
                entry: crate::backend::curve::parameter::cubic;
                targets: [Simd, Simd, Simd];
            }
            crossover(filter: &mut crate::filter::Crossover, input: &[&[f32]], bands: &mut [&mut [f32]]) -> usize {
                simd: crate::filter::Crossover::split_simd;
                scalar: crate::filter::Crossover::split_scalar;
                entry: crate::filter::Crossover::split;
                targets: [Simd, Scalar, Simd];
            }
            sanitize(samples: &mut [f32]) -> () {
                simd: crate::backend::simd::sanitize_kernel;
                entry: crate::sanitize;
                targets: [Simd, Simd, Simd];
            }
            scale_in_place(samples: &mut [f32], gain: f32) -> usize {
                simd: crate::backend::simd::scale_in_place_kernel;
                entry: crate::scale_in_place;
                targets: [Simd, Simd, Simd];
            }
            crossfade_linear(outgoing: &[f32], samples: &mut [f32], channels: std::num::NonZeroUsize, first: usize, frames: usize) -> usize {
                simd: crate::backend::simd::crossfade_linear_kernel;
                entry: crate::crossfade_linear;
                targets: [Simd, Simd, Simd];
            }
            multiply_squared_in_place(samples: &mut [f32], square: &[f32], gains: &[f32]) -> usize {
                simd: crate::backend::simd::multiply_squared_kernel;
                entry: crate::multiply_squared_in_place;
                targets: [Simd, Simd, Simd];
            }
            last_loud(samples: &[f32], limit: f32) -> Option<usize> {
                simd: crate::backend::simd::last_loud_kernel;
                entry: crate::last_loud;
                targets: [Simd, Simd, Simd];
            }
            fade_gains(curve: crate::fade::FadeCurve, positions: &[f32], outgoing: &mut [f32], incoming: &mut [f32]) -> usize {
                simd: crate::backend::curve::fade::gains_kernel;
                entry: crate::fade::gains;
                targets: [Simd, Simd, Simd];
            }
            attack_release(release: f32, gain: &mut f32, targets: &mut [f32]) -> usize {
                simd: crate::backend::envelope::attack_release_kernel;
                entry: crate::backend::attack_release;
                targets: [Simd, Simd, Simd];
            }
            one_pole_low_pass(coefficient: f32, state: &mut [f32], planes: &mut [&mut [f32]]) -> usize {
                simd: crate::backend::one_pole::kernel::low_pass_kernel;
                entry: crate::backend::one_pole_low_pass;
                targets: [Simd, Simd, Simd];
            }
            all_finite(samples: &[f32]) -> bool {
                simd: crate::backend::window::all_finite_kernel;
                entry: crate::backend::all_finite;
                targets: [Simd, Simd, Simd];
            }
            centred_sums(input: &[f32], half: usize, first: usize, output: &mut [f32]) -> usize {
                simd: crate::backend::centred::sums_kernel;
                entry: crate::backend::centred::sums;
                targets: [Simd, Simd, Simd];
            }
            centred_maxima(input: &[f32], half: usize, first: usize, output: &mut [f32]) -> usize {
                simd: crate::backend::centred::maxima_kernel;
                entry: crate::backend::centred::maxima;
                targets: [Simd, Simd, Simd];
            }
            sum_squares(samples: &[f32]) -> f32 {
                simd: crate::backend::portable::sum_squares_kernel;
                platform: crate::backend::accelerate::sum_squares;
                entry: crate::sum_squares;
                targets: [Platform, Simd, Simd];
            }
            affine(samples: &mut [f32], scale: f32, offset: f32) -> usize {
                simd: crate::backend::portable::affine_kernel;
                platform: crate::backend::accelerate::affine;
                entry: crate::affine;
                targets: [Platform, Simd, Simd];
            }
            sub(x: &mut [f32], y: &[f32]) -> usize {
                simd: crate::backend::portable::sub_kernel;
                platform: crate::backend::accelerate::sub;
                entry: crate::sub;
                targets: [Platform, Simd, Simd];
            }
            scale_add(x: &[f32], gain: f32, acc: &mut [f32]) -> usize {
                simd: crate::backend::portable::scale_add_kernel;
                platform: crate::backend::accelerate::scale_add;
                entry: crate::scale_add;
                targets: [Platform, Simd, Simd];
            }
            add(x: &[f32], acc: &mut [f32]) -> usize {
                simd: crate::backend::portable::add_kernel;
                platform: crate::backend::accelerate::add;
                entry: crate::add;
                targets: [Platform, Simd, Simd];
            }
            multiply_in_place(samples: &mut [f32], gains: &[f32]) -> usize {
                simd: crate::backend::portable::multiply_in_place_kernel;
                platform: crate::backend::accelerate::multiply_in_place;
                entry: crate::multiply_in_place;
                targets: [Platform, Simd, Simd];
            }
            narrow_f64(input: &[f64], output: &mut [f32]) -> usize {
                simd: crate::backend::simd::narrow_kernel;
                platform: crate::backend::accelerate::narrow_f64;
                entry: crate::narrow_f64;
                targets: [Platform, Simd, Simd];
            }
            svf_gains(cutoffs: &[f64], rate: f64, gains: &mut [f64]) -> () {
                simd: crate::backend::portable::svf_gains_kernel;
                platform: crate::backend::accelerate::svf_gains;
                entry: crate::backend::svf::svf_gains;
                targets: [Platform, Simd, Simd];
            }
            sine_f64(input: &[f64], output: &mut [f64]) -> usize {
                scalar: crate::backend::portable::sine_f64_scalar;
                platform: crate::backend::accelerate::sine_f64;
                entry: crate::sine_f64;
                targets: [Platform, Scalar, Scalar];
            }
            interpolate(method: crate::interp::Interpolation, window: &[f32], positions: &[f32], output: &mut [f32]) -> Result<usize, crate::interp::InterpError> {
                scalar: crate::backend::interpolate::interpolate;
                platform: crate::backend::accelerate::interpolate;
                entry: crate::interp::interpolate;
                targets: [Platform, Scalar, Scalar];
            }
        }
    };
}

macro_rules! dispatch_routes {
    ($($mode:tt)*) => {
        $crate::backend::route::dispatch::dispatch_routes! { $($mode)*
            first_quiet[P: std::ops::Deref<Target = [f32]>](planes: &[P], range: std::ops::Range<usize>, limit: f32) -> usize
            => (planes: &[&[f32]], range: std::ops::Range<usize>, limit: f32) -> usize {
                simd: crate::backend::simd::first_quiet_kernel;
                entry: crate::backend::first_quiet::<&[f32]>;
                targets: [Simd, Simd, Simd];
            }
            biquad_window[F: Fn(usize, usize) -> [f32; 5]](samples: &mut [f32], channels: usize, sections: usize, coefficients: F) -> ()
            => (samples: &mut [f32], channels: usize, sections: usize, coefficients: fn(usize, usize) -> [f32; 5]) -> () {
                simd: crate::backend::window::window_kernel;
                entry: crate::backend::biquad_window::<fn(usize, usize) -> [f32; 5]>;
                targets: [Simd, Simd, Simd];
            }
            fir_begin_block[const TAPS: usize, const PHASES: usize, const CHANNELS: usize, const HISTORY: usize](detector: &mut crate::filter::Fir<TAPS, PHASES, CHANNELS, HISTORY>, channels: &[&mut [f32]], threshold: f32) -> bool
            => (detector: &mut crate::filter::Fir<17, 7, 1, 9>, channels: &[&mut [f32]], threshold: f32) -> bool {
                simd: crate::filter::Fir::begin_block_kernel;
                entry: crate::filter::Fir::<17, 7, 1, 9>::begin_block;
                targets: [Simd, Simd, Simd];
            }
            fir_process[const TAPS: usize, const PHASES: usize, const CHANNELS: usize, const HISTORY: usize](detector: &mut crate::filter::Fir<TAPS, PHASES, CHANNELS, HISTORY>, channel: usize, raw: &[f32], current: &[f32], peaks: &mut [f32]) -> usize
            => (detector: &mut crate::filter::Fir<17, 7, 1, 9>, channel: usize, raw: &[f32], current: &[f32], peaks: &mut [f32]) -> usize {
                simd: crate::filter::Fir::process_kernel;
                entry: crate::filter::Fir::<17, 7, 1, 9>::process_overloaded;
                targets: [Simd, Simd, Simd];
            }
            fir_magnitude[const TAPS: usize, const PHASES: usize, const CHANNELS: usize, const HISTORY: usize](detector: &mut crate::filter::Fir<TAPS, PHASES, CHANNELS, HISTORY>, channel: usize, raw: &[f32], current: &[f32], peaks: &mut [f32]) -> usize
            => (detector: &mut crate::filter::Fir<17, 7, 1, 9>, channel: usize, raw: &[f32], current: &[f32], peaks: &mut [f32]) -> usize {
                simd: crate::filter::Fir::magnitude_kernel;
                entry: crate::filter::Fir::<17, 7, 1, 9>::process_quiet;
                targets: [Simd, Simd, Simd];
            }
            svf_fixed[const CHANNELS: usize, P: std::ops::DerefMut<Target = [f32]>](filter: &mut crate::filter::StateVariableFilter<CHANNELS>, planes: &mut [P], range: std::ops::Range<usize>, design: &crate::filter::SvfDesign) -> Result<(), crate::filter::FilterError>
            => (filter: &mut crate::filter::StateVariableFilter<2>, planes: &mut [&mut [f32]], range: std::ops::Range<usize>, design: &crate::filter::SvfDesign) -> Result<(), crate::filter::FilterError> {
                simd: crate::filter::StateVariableFilter::process_fixed_simd;
                scalar: crate::filter::StateVariableFilter::process_fixed_scalar;
                entry: crate::filter::StateVariableFilter::<2>::process_fixed;
                targets: [Scalar, Simd, Simd];
            }
            svf_process[const CHANNELS: usize, P: std::ops::DerefMut<Target = [f32]>](filter: &mut crate::filter::StateVariableFilter<CHANNELS>, planes: &mut [P], range: std::ops::Range<usize>, cutoffs: &[f64], params: (std::num::NonZeroU32, f64, crate::filter::Response)) -> Result<(), crate::filter::FilterError>
            => (filter: &mut crate::filter::StateVariableFilter<2>, planes: &mut [&mut [f32]], range: std::ops::Range<usize>, cutoffs: &[f64], params: (std::num::NonZeroU32, f64, crate::filter::Response)) -> Result<(), crate::filter::FilterError> {
                simd: crate::filter::StateVariableFilter::process_simd;
                scalar: crate::filter::StateVariableFilter::process_scalar;
                entry: |filter: &mut crate::filter::StateVariableFilter<2>, planes: &mut [&mut [f32]], range, cutoffs, (rate, q, response)| filter.process(planes, range, cutoffs, rate, q, response);
                targets: [Scalar, Simd, Simd];
            }
            allpass_cascade_pair[const CHANNELS: usize, const STAGES: usize, P: std::ops::DerefMut<Target = [f32]>](cascade: &mut crate::filter::AllPassCascade<CHANNELS, STAGES>, planes: &mut [P], range: std::ops::Range<usize>, cutoffs: [&[f64]; CHANNELS], params: (std::num::NonZeroU32, f64)) -> Result<(), crate::filter::FilterError>
            => (cascade: &mut crate::filter::AllPassCascade<2, 6>, planes: &mut [&mut [f32]], range: std::ops::Range<usize>, cutoffs: [&[f64]; 2], params: (std::num::NonZeroU32, f64)) -> Result<(), crate::filter::FilterError> {
                simd: crate::filter::AllPassCascade::process_simd;
                scalar: crate::filter::AllPassCascade::process_scalar;
                entry: |cascade: &mut crate::filter::AllPassCascade<2, 6>, planes: &mut [&mut [f32]], range, cutoffs, (rate, feedback)| cascade.process(planes, range, cutoffs, rate, feedback);
                targets: [Scalar, Simd, Simd];
            }
            layout_deinterleave[Vout: AsMut<[f32]>](input: &[f32], channels: std::num::NonZeroUsize, output: &mut [Vout], range: std::ops::Range<usize>) -> usize
            => (input: &[f32], channels: std::num::NonZeroUsize, output: &mut [&mut [f32]], range: std::ops::Range<usize>) -> usize {
                simd: crate::backend::layout::api::split_kernel;
                scalar: crate::backend::layout::api::split_scalar;
                platform: crate::backend::layout::platform::split_variable;
                entry: crate::backend::layout::split::<&mut [f32]>;
                targets: [Platform, Scalar, Simd];
            }
        }
    };
}

macro_rules! stateful_routes {
    ($($mode:tt)*) => {
        $crate::backend::route::stateful::type_routes! { $($mode)*
            biquad_cascade {
                type Cascade {
                    platform: crate::backend::accelerate::Cascade;
                    simd: crate::backend::cascade::core::Cascade;
                }
                runner: crate::backend::route::runners::CascadeRunner;
                kernel: fn(&mut crate::backend::route::runners::CascadeRunner, &mut [&mut [f32]], std::ops::Range<usize>) -> Result<(), crate::filter::FilterError>;
                platform_run: crate::backend::route::runners::CascadeRunner::run_platform;
                simd_run: crate::backend::route::runners::CascadeRunner::run_simd;
                simd_on_apple: true;
                entry: crate::backend::route::runners::CascadeRunner::run_entry;
                targets: [Platform, Simd, Simd];
            }
        }
    };
}

#[cfg(any(
    test,
    feature = "routes",
    not(any(target_os = "macos", target_os = "ios"))
))]
mod cascade_items {
    macro_rules! cascade_routes {
        ($($mode:tt)*) => {
            $crate::backend::route::dispatch::dispatch_routes! { $($mode)*
                cascade_process[P: std::ops::DerefMut<Target = [f32]>](coefficients: &[[f32; 5]], state: &mut [[f32; 4]], sections: std::num::NonZeroUsize, planes: &mut [P], range: std::ops::Range<usize>) -> ()
                => (coefficients: &[[f32; 5]], state: &mut [[f32; 4]], sections: std::num::NonZeroUsize, planes: &mut [&mut [f32]], range: std::ops::Range<usize>) -> () {
                    simd: crate::backend::cascade::core::cascade_kernel;
                    entry: |coefficients, state, sections, planes, range| $crate::backend::route::route!(crate::backend::route::table::cascade_process => (coefficients, state, sections, planes, range));
                    targets: [Simd, Simd, Simd];
                }
            }
        };
    }

    cascade_routes!(@dispatch);

    #[cfg(feature = "routes")]
    pub(super) mod measured {
        cascade_routes!(@public);
    }
}

#[cfg(feature = "spectrum")]
mod spectrum_items {
    macro_rules! spectrum_routes {
        ($($mode:tt)*) => {
            $crate::backend::route::mechanism::routes! { $($mode)*
                prediction_difference(bins: [&[f32]; 2], history: [&mut [f32]; 4]) -> f32 {
                    simd: crate::backend::bins::prediction_kernel;
                    entry: crate::backend::prediction_difference;
                    targets: [Simd, Simd, Simd];
                }
                correlate(signal: &[f32], kernel: &[f32], output: &mut [f32]) -> usize {
                    simd: crate::backend::spectrum::kernels::correlate_kernel;
                    platform: crate::backend::accelerate::correlate;
                    entry: crate::backend::route::table::correlate::invoke;
                    targets: [Platform, Simd, Simd];
                }
                multiply(a: &[f32], b: &[f32], output: &mut [f32]) -> usize {
                    simd: crate::backend::portable::multiply_kernel;
                    platform: crate::backend::accelerate::multiply;
                    entry: crate::backend::route::table::multiply::invoke;
                    targets: [Platform, Simd, Simd];
                }
            }
        };
    }

    macro_rules! spectrum_stateful {
        ($($mode:tt)*) => {
            $crate::backend::route::stateful::type_routes! { $($mode)*
                fft_dft {
                    type Dft {
                        platform: crate::backend::accelerate::Dft;
                        simd: crate::backend::spectrum::Dft;
                    }
                    type Work {
                        platform: crate::backend::accelerate::Work;
                        simd: crate::backend::spectrum::Work;
                    }
                    runner: crate::backend::route::runners::FftRunner;
                    kernel: for<'a> fn(&'a mut crate::backend::route::runners::FftRunner, &[f32]) -> Result<[&'a [f32]; 2], crate::spectrum::SpectrumError>;
                    platform_run: crate::backend::route::runners::FftRunner::run_target;
                    simd_run: crate::backend::route::runners::FftRunner::run_target;
                    simd_on_apple: false;
                    entry: crate::backend::route::runners::FftRunner::run_entry;
                    targets: [Platform, Simd, Simd];
                }
            }
        };
    }

    spectrum_routes!();
    spectrum_stateful!();

    #[cfg(feature = "routes")]
    pub(super) mod measured {
        spectrum_routes!(@public);
        spectrum_stateful!(@public);
    }
}

vector_routes!();
dispatch_routes!(@dispatch);
stateful_routes!();

#[cfg(any(
    test,
    feature = "routes",
    not(any(target_os = "macos", target_os = "ios"))
))]
pub(crate) use cascade_items::cascade_process;
#[cfg(feature = "spectrum")]
pub(crate) use spectrum_items::{correlate, fft_dft, multiply, prediction_difference};

#[cfg(feature = "routes")]
pub mod measured {
    vector_routes!(@public);
    dispatch_routes!(@public);
    stateful_routes!(@public);
    pub use super::cascade_items::measured::cascade_process;
    #[cfg(feature = "spectrum")]
    pub use super::spectrum_items::measured::{
        correlate, fft_dft, multiply, prediction_difference,
    };
}
