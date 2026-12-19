use fearless_simd::{Level, dispatch};
use kithara_test_utils::{
    bufpool::{pools, pools_with_budget},
    kithara,
};
use num_traits::ToPrimitive;

use super::{Dft, Work, kernels};
use crate::{
    backend::route::table,
    spectrum::{Fft, FftLen, SpectrumError, hann, oracle},
};

const LENGTHS: [usize; 7] = [16, 48, 80, 240, 1024, 3072, 4096];
const UNWRITTEN: f32 = -1.0;
const TAPS: [usize; 5] = [1, 3, 7, 64, 257];
/// Forward then inverse accumulates two transforms of rounding.
const ROUND_TRIP_SNR_DB: f64 = 80.0;
type Forward = fn(FftLen, &[f32]) -> Result<[Vec<f32>; 2], SpectrumError>;
type Inverse = fn(FftLen, [&[f32]; 2]) -> Result<Vec<f32>, SpectrumError>;
type Correlate = fn(&[f32], &[f32], &mut [f32]) -> usize;

/// One backend's sliding dot product.
struct Correlation {
    name: &'static str,
    correlate: Correlate,
}

fn correlations() -> Vec<Correlation> {
    let fallback: Correlate = |signal, kernel, output| dispatch!(Level::fallback(), simd => kernels::correlate_kernel(simd, signal, kernel, output));
    table::correlate::routes()
        .chain([("fallback", fallback)])
        .map(|(name, correlate)| Correlation { name, correlate })
        .collect()
}

fn portable_forward(len: FftLen, signal: &[f32]) -> Result<[Vec<f32>; 2], SpectrumError> {
    let dft = Dft::try_from(len)?;
    let mut work: Work = dft.work(&pools()).expect("the work fits the region");
    work.input_mut().copy_from_slice(signal);
    let (mut re, mut im) = (vec![UNWRITTEN; len.bins()], vec![UNWRITTEN; len.bins()]);
    dft.forward(&mut work, [&mut re, &mut im])?;
    Ok([re, im])
}

fn portable_inverse(len: FftLen, [re, im]: [&[f32]; 2]) -> Result<Vec<f32>, SpectrumError> {
    let dft = Dft::try_from(len)?;
    let mut work: Work = dft.work(&pools()).expect("the work fits the region");
    let mut output = vec![UNWRITTEN; len.get()];
    dft.inverse(&mut work, [re, im], &mut output)?;
    Ok(output)
}

/// One backend's DFT and the window gain that undoes its scaling.
struct Transform {
    name: &'static str,
    forward: Forward,
    inverse: Inverse,
    scale: f32,
}

fn transforms() -> Vec<Transform> {
    Vec::from([Transform {
        name: "portable",
        forward: portable_forward,
        inverse: portable_inverse,
        scale: Dft::WINDOW_SCALE,
    }])
}

/// The Accelerate rows of the transform matrix; the backend exists only on Apple.
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple {
    use kithara_test_utils::bufpool::pools;

    use super::{Transform, UNWRITTEN};
    use crate::{
        backend::accelerate,
        spectrum::{FftLen, SpectrumError},
    };

    fn forward(len: FftLen, signal: &[f32]) -> Result<[Vec<f32>; 2], SpectrumError> {
        let dft = accelerate::Dft::try_from(len)?;
        let mut work: accelerate::Work = dft.work(&pools()).expect("the work fits the region");
        work.input_mut().copy_from_slice(signal);
        let (mut re, mut im) = (vec![UNWRITTEN; len.bins()], vec![UNWRITTEN; len.bins()]);
        dft.forward(&mut work, [&mut re, &mut im])?;
        Ok([re, im])
    }

    fn inverse(len: FftLen, [re, im]: [&[f32]; 2]) -> Result<Vec<f32>, SpectrumError> {
        let dft = accelerate::Dft::try_from(len)?;
        let mut work: accelerate::Work = dft.work(&pools()).expect("the work fits the region");
        let mut output = vec![UNWRITTEN; len.get()];
        dft.inverse(&mut work, [re, im], &mut output)?;
        Ok(output)
    }

    pub(super) fn transforms() -> Vec<Transform> {
        Vec::from([Transform {
            forward,
            inverse,
            name: "accelerate",
            scale: accelerate::Dft::WINDOW_SCALE,
        }])
    }
}

#[kithara::test]
#[case::portable(transforms)]
#[case::accelerate(platform = apple, apple::transforms)]
fn every_backend_dft_times_its_window_scale_tracks_a_direct_dft(
    #[case] rows: fn() -> Vec<Transform>,
) {
    let rows = rows();
    for len in LENGTHS {
        let signal = oracle::mix(len);
        let want = oracle::dft(&signal);
        let len = FftLen::new(len).expect("the test lengths are FFT lengths");
        for row in &rows {
            let name = row.name;
            let scaled = |plane: Vec<f32>| -> Vec<f32> {
                plane.into_iter().map(|value| value * row.scale).collect()
            };
            let [re, im] = (row.forward)(len, &signal).expect("every FFT length builds");
            let snr = oracle::snr([&scaled(re), &scaled(im)], &want);
            assert!(
                snr >= oracle::DFT_SNR_DB,
                "{name} at {}: {snr} dB",
                len.get()
            );
        }
    }
}

fn seeded_noise(len: usize) -> Vec<f32> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let bits = u16::try_from(state >> 48).unwrap_or(0);
            let unit = f32::from(bits) / f32::from(u16::MAX);
            2.0 * unit - 1.0
        })
        .collect()
}

fn recover(row: &Transform, len: FftLen, signal: &[f32]) -> Vec<f32> {
    let [re, im] = (row.forward)(len, signal).expect("every FFT length builds");
    let scaled = |plane: Vec<f32>| -> Vec<f32> {
        plane.into_iter().map(|value| value * row.scale).collect()
    };
    (row.inverse)(len, [&scaled(re), &scaled(im)]).expect("the unscaled bins invert")
}

fn time_snr(got: &[f32], want: &[f32]) -> f64 {
    let (signal, error) =
        got.iter()
            .zip(want)
            .fold((0.0_f64, 0.0_f64), |(signal, error), (got, want)| {
                let got = f64::from(*got);
                let want = f64::from(*want);
                let delta = got - want;
                (want.mul_add(want, signal), delta.mul_add(delta, error))
            });
    10.0 * (signal / error).log10()
}

fn assert_round_trip(name: &str, case: &str, len: FftLen, signal: &[f32], recovered: &[f32]) {
    assert_eq!(
        recovered.len(),
        signal.len(),
        "{name} {case} at {}",
        len.get()
    );
    let snr = time_snr(recovered, signal);
    assert!(
        snr >= ROUND_TRIP_SNR_DB,
        "{name} {case} at {}: {snr} dB",
        len.get()
    );
}

#[kithara::test]
#[case::portable(transforms)]
#[case::accelerate(platform = apple, apple::transforms)]
fn every_backend_round_trip_recovers_the_unwindowed_frame(#[case] rows: fn() -> Vec<Transform>) {
    let rows = rows();
    for len in (16..=4096).filter(|len| FftLen::new(*len).is_ok()) {
        let fft_len = FftLen::new(len).expect("the test lengths are FFT lengths");
        let dc = vec![0.75_f32; len];
        let nyquist: Vec<f32> = (0..len)
            .map(|n| if n.is_multiple_of(2) { 1.0 } else { -1.0 })
            .collect();
        let mix = oracle::mix(len);
        let noise = seeded_noise(len);
        for row in &rows {
            for (case, signal) in [
                ("dc", dc.as_slice()),
                ("nyquist", nyquist.as_slice()),
                ("mix", mix.as_slice()),
                ("noise", noise.as_slice()),
            ] {
                let recovered = recover(row, fft_len, signal);
                assert_round_trip(row.name, case, fft_len, signal, &recovered);
            }
        }
    }
}

#[kithara::test]
fn portable_work_pool_accounts_for_complex_planes() {
    let len = FftLen::new(1024).expect("valid FFT length");
    let dft = Dft::try_from(len).expect("FFT setup");
    let input_bytes = len.get().saturating_mul(size_of::<f32>());
    assert!(dft.work(&pools_with_budget(input_bytes)).is_err());
    let region = pools();
    let _work = dft.work(&region).expect("work fits");
    let output_bytes = len.bins().saturating_mul(size_of::<[f32; 2]>());
    assert!(region.stats().allocated_bytes >= input_bytes.saturating_add(output_bytes));
}

#[kithara::test]
fn spectrum_pool_accounts_for_the_symmetric_window() {
    let len = FftLen::new(1024).expect("valid FFT length");
    let dft = table::fft_dft::Dft::try_from(len).expect("FFT setup");
    let reference = pools();
    let _work = dft.work(&reference).expect("work fits");
    let window_and_bins = len.get().saturating_add(len.bins().saturating_mul(2));
    let required = reference
        .stats()
        .allocated_bytes
        .saturating_add(window_and_bins.saturating_mul(size_of::<f32>()));
    let region = pools();
    let fft = Fft::new(len).expect("FFT setup");
    let _spectrum = fft.spectrum(&region).expect("spectrum fits");
    assert!(region.stats().allocated_bytes >= required);
}

#[kithara::test]
fn every_representable_fft_length_factor_and_exponent_is_admitted() {
    for odd in [1_usize, 3, 5, 15] {
        for exponent in 4..usize::BITS {
            let Some(len) = 1_usize
                .checked_shl(exponent)
                .and_then(|power| odd.checked_mul(power))
            else {
                continue;
            };
            assert_eq!(
                FftLen::new(len)
                    .expect("admitted factor and exponent")
                    .get(),
                len
            );
        }
    }
}

#[kithara::test]
fn every_routed_fft_dft_matches_the_windowed_direct_dft() {
    for len in LENGTHS {
        let signal = oracle::mix(len);
        let len = FftLen::new(len).expect("the test lengths are FFT lengths");
        let window = hann(len, 1.0);
        let windowed: Vec<f32> = signal
            .iter()
            .zip(window.iter())
            .map(|(sample, gain)| *sample * *gain)
            .collect();
        let want = oracle::dft(&windowed);
        let mut runner = table::fft_dft::Runner::new(len, &pools()).expect("fft runner");
        for (name, run) in table::fft_dft::routes() {
            let bins = run(&mut runner, &signal).expect("routed forward DFT");
            let snr = oracle::snr(bins, &want);
            assert!(
                snr >= oracle::DFT_SNR_DB,
                "{name} at {}: {snr} dB",
                len.get()
            );
        }
    }
}

/// Reductions stay within `N·ε·Σ|terms|` of the `f64` sum (spec, reduction
/// level).
#[kithara::test]
#[case::routed(correlations)]
fn correlate_tracks_the_f64_sliding_dot_product_on_every_backend(
    #[case] rows: fn() -> Vec<Correlation>,
) {
    /// Lags beyond the longest kernel.
    const EXTRA: usize = 300;

    for row in rows() {
        let name = row.name;
        for taps in TAPS {
            let signal = oracle::mix(taps.saturating_add(EXTRA));
            let kernel = oracle::mix(taps);
            let lags = EXTRA.saturating_add(1);
            let mut output = vec![UNWRITTEN; lags.saturating_add(1)];
            assert_eq!(
                (row.correlate)(&signal, &kernel, &mut output),
                lags,
                "{name}: lags at {taps} taps"
            );
            let reach = taps.to_f64().unwrap_or(f64::NAN) * f64::from(f32::EPSILON);
            for (lag, got) in output.iter().take(lags).enumerate() {
                let (want, size) = signal.iter().skip(lag).zip(&kernel).fold(
                    (0.0_f64, 0.0_f64),
                    |(sum, size), (x, y)| {
                        let term = f64::from(*x) * f64::from(*y);
                        (sum + term, size + term.abs())
                    },
                );
                assert!(
                    (f64::from(*got) - want).abs() <= reach * size,
                    "{name}: lag {lag} of {taps} taps: {got}, f64 {want}"
                );
            }
            assert_eq!(
                output.last().map(|value| value.to_bits()),
                Some(UNWRITTEN.to_bits()),
                "{name}: wrote past {lags} lags"
            );
            assert_eq!(
                (row.correlate)(&kernel, &signal, &mut output),
                0,
                "{name}: a kernel longer than the signal"
            );
        }
        assert_eq!(
            (row.correlate)(&[1.0_f32], &[], &mut [UNWRITTEN]),
            0,
            "{name}: an empty kernel"
        );
    }
}
