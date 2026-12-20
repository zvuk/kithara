use std::{num::NonZeroUsize, ops::Range};

use crate::{
    backend::cascade::core::Cascade,
    filter::{Biquad, Coefficients, FilterError, in_f32},
};

macro_rules! cascade_forms {
    ($($name:ident => $field:ident),+) => {$(
        pub(crate) fn $name(&mut self, planes: &mut [&mut [f32]], range: Range<usize>) -> Result<(), FilterError> {
            self.$field.process(planes, range)
        }
    )+};
}

macro_rules! define_cascade_runner {
    ($vis:vis $(, $field:ident: $platform:ty)?) => {
        /// Independent native cascade states and the public Biquad entry lifecycle.
        $vis struct CascadeRunner {
            $($field: $platform,)?
            simd: Cascade,
            entry: Biquad,
        }

        impl CascadeRunner {
            /// Initializes every form with the same shape and coefficients.
            ///
            /// # Errors
            /// Returns [`FilterError`] on refused shape, setup or coefficients.
            $vis fn new(
                channels: NonZeroUsize,
                sections: NonZeroUsize,
                coefficients: Coefficients<f64>,
            ) -> Result<Self, FilterError> {
                let values = in_f32(coefficients)?;
                let mut simd = Cascade::new(channels, sections)?;
                let mut entry = Biquad::new(channels, sections)?;
                $(let mut $field = <$platform>::new(channels, sections)?;)?
                for section in 0..sections.get() {
                    simd.set_section(section, 0..channels.get(), values)?;
                    entry.retune(section, coefficients)?;
                    $($field.set_section(section, 0..channels.get(), values)?;)?
                }
                Ok(Self { $($field,)? simd, entry })
            }

            /// Clears all held histories.
            $vis fn reset(&mut self) {
                $(self.$field.reset();)?
                self.simd.reset();
                self.entry.reset();
            }

            $(pub(crate) fn run_platform(&mut self, planes: &mut [&mut [f32]], range: Range<usize>) -> Result<(), FilterError> {
                self.$field.process(planes, range)
            })?
            cascade_forms!(run_simd => simd, run_entry => entry);
        }
    };
}

#[cfg(all(feature = "routes", any(target_os = "macos", target_os = "ios")))]
define_cascade_runner!(pub, platform: crate::backend::accelerate::Cascade);

#[cfg(all(not(feature = "routes"), any(target_os = "macos", target_os = "ios")))]
define_cascade_runner!(pub(crate), platform: crate::backend::accelerate::Cascade);

#[cfg(all(feature = "routes", not(any(target_os = "macos", target_os = "ios"))))]
define_cascade_runner!(pub);

#[cfg(all(
    not(feature = "routes"),
    not(any(target_os = "macos", target_os = "ios"))
))]
define_cascade_runner!(pub(crate));

#[cfg(feature = "spectrum")]
mod fft {
    use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    use crate::backend::accelerate::{Dft as TargetDft, Work as TargetWork};
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    use crate::backend::spectrum::{Dft as TargetDft, Work as TargetWork};
    use crate::{
        backend::route::{route, table},
        spectrum::{Fft, FftLen, Spectrum, SpectrumError, fill_hann},
    };

    macro_rules! define_fft_runner {
        ($vis:vis) => {
            /// Prepared stateful DFT runner sharing one signature across available target forms and `entry`.
            $vis struct FftRunner {
                dft: TargetDft,
                work: TargetWork,
                window: SampleBuffer,
                entry_fft: Fft,
                entry_spectrum: Spectrum,
                bins: [SampleBuffer; 2],
            }

            impl FftRunner {
                /// Initializes target-available DFT forms and the public `Fft` entry from `pools`.
                ///
                /// # Errors
                /// [`SpectrumError`] if backend DFT setup fails or `PoolRegion` cannot supply scratch planes.
                $vis fn new<S: HasPool<f32>>(
                    len: FftLen,
                    pools: &PoolRegion<S>,
                ) -> Result<Self, SpectrumError> {
                    let entry_fft = Fft::new(len)?;
                    let entry_spectrum = entry_fft
                        .spectrum(pools)
                        .map_err(|_| SpectrumError::Setup)?;
                    let dft = TargetDft::try_from(len)?;
                    let work = dft.work(pools).map_err(|_| SpectrumError::Setup)?;
                    let mut window = pools.get_with_len::<f32>(len.get())
                        .map_err(|_| SpectrumError::Setup)?;
                    fill_hann(&mut window, len, TargetDft::WINDOW_SCALE);
                    let plane = || {
                        pools
                            .get_with_len::<f32>(len.bins())
                            .map_err(|_| SpectrumError::Setup)
                    };
                    Ok(Self {
                        dft,
                        work,
                        window,
                        entry_fft,
                        entry_spectrum,
                        bins: [plane()?, plane()?],
                    })
                }

                pub(crate) fn run_target(&mut self, frame: &[f32]) -> Result<[&[f32]; 2], SpectrumError> {
                    let [re, im] = &mut self.bins;
                    let (signal, padding) = self
                        .work
                        .input_mut()
                        .split_at_mut_checked(frame.len())
                        .ok_or(SpectrumError::Shape)?;
                    let _ = route!(table::multiply => (frame, &self.window, signal));
                    padding.fill(0.0);
                    self.dft.forward(&mut self.work, [re, im])?;
                    Ok([re, im])
                }

                /// Runs public `Fft::forward` and borrows its spectrum without copying it.
                pub(crate) fn run_entry(&mut self, frame: &[f32]) -> Result<[&[f32]; 2], SpectrumError> {
                    self.entry_fft.forward(frame, &mut self.entry_spectrum)?;
                    Ok([self.entry_spectrum.re(), self.entry_spectrum.im()])
                }
            }
        };
    }

    #[cfg(feature = "routes")]
    define_fft_runner!(pub);

    #[cfg(not(feature = "routes"))]
    define_fft_runner!(pub(crate));

    #[cfg(test)]
    mod tests {
        use kithara_test_utils::{bufpool::pools, kithara};

        use super::*;

        #[kithara::test]
        fn fft_forms_borrow_their_output_storage() {
            let mut runner =
                FftRunner::new(FftLen::new(16).expect("length"), &pools()).expect("runner");
            let native = runner.bins.each_ref().map(|p| p.as_ptr());
            let public = [
                runner.entry_spectrum.re().as_ptr(),
                runner.entry_spectrum.im().as_ptr(),
            ];
            let out = runner.run_target(&[0.25; 16]).expect("native transform");
            assert_eq!(out.map(<[f32]>::as_ptr), native);
            let out = runner.run_entry(&[0.25; 16]).expect("entry transform");
            assert_eq!(out.map(<[f32]>::as_ptr), public);
            assert_eq!(runner.run_entry(&[0.0; 17]), Err(SpectrumError::Shape));
        }
    }
}

#[cfg(feature = "spectrum")]
pub(crate) use fft::FftRunner;
