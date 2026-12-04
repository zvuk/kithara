use std::{num::NonZeroUsize, ops::Range};

use crate::{
    backend::cascade::core::Cascade,
    filter::{Biquad, Coefficients, FilterError, in_f32},
};

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod platform_cascade {
    use std::{num::NonZeroUsize, ops::Range};

    use crate::{backend::accelerate, filter::FilterError};

    pub(super) type State = accelerate::Cascade;

    pub(super) fn new(
        channels: NonZeroUsize,
        sections: NonZeroUsize,
        values: [f32; 5],
    ) -> Result<State, FilterError> {
        let mut inner = accelerate::Cascade::new(channels, sections)?;
        for section in 0..sections.get() {
            inner.set_section(section, 0..channels.get(), values)?;
        }
        Ok(inner)
    }

    pub(super) fn reset(state: &mut State) {
        state.reset();
    }

    pub(super) fn process(
        state: &mut State,
        planes: &mut [&mut [f32]],
        range: Range<usize>,
    ) -> Result<(), FilterError> {
        state.process(planes, range)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
mod platform_cascade {
    use std::num::NonZeroUsize;

    use crate::filter::FilterError;

    pub(super) type State = ();

    pub(super) const fn new(
        _channels: NonZeroUsize,
        _sections: NonZeroUsize,
        _values: [f32; 5],
    ) -> Result<State, FilterError> {
        Ok(())
    }

    pub(super) const fn reset(_state: &mut State) {}
}

macro_rules! define_cascade_runner {
    ($vis:vis) => {
        /// Prepared stateful cascade runner sharing one signature across Accelerate, SIMD, and entry forms.
        $vis struct CascadeRunner {
            platform: platform_cascade::State,
            simd: Cascade,
            entry: Biquad,
        }

        impl CascadeRunner {
            /// Initializes every cascade form with the same shape and section coefficients.
            ///
            /// # Errors
            /// [`FilterError`] if the backend rejects the channel/section shape or coefficients.
            $vis fn new(
                channels: NonZeroUsize,
                sections: NonZeroUsize,
                coefficients: Coefficients<f64>,
            ) -> Result<Self, FilterError> {
                let values = in_f32(coefficients)?;
                let mut simd = Cascade::new(channels, sections)?;
                let mut entry = Biquad::new(channels, sections)?;
                for section in 0..sections.get() {
                    simd.set_section(section, 0..channels.get(), values)?;
                    entry.retune(section, coefficients)?;
                }
                Ok(Self {
                    platform: platform_cascade::new(channels, sections, values)?,
                    simd,
                    entry,
                })
            }

            /// Resets delay state across all held cascade instances.
            $vis fn reset(&mut self) {
                platform_cascade::reset(&mut self.platform);
                self.simd.reset();
                self.entry.reset();
            }
        }
    };
}

#[cfg(feature = "routes")]
define_cascade_runner!(pub);
#[cfg(not(feature = "routes"))]
define_cascade_runner!(pub(crate));

impl CascadeRunner {
    /// Processes `range` through Accelerate `Cascade`.
    ///
    /// # Errors
    /// [`FilterError`] on shape mismatch.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub(crate) fn run_platform(
        &mut self,
        planes: &mut [&mut [f32]],
        range: Range<usize>,
    ) -> Result<(), FilterError> {
        platform_cascade::process(&mut self.platform, planes, range)
    }

    /// Processes `range` through portable SIMD `Cascade`.
    ///
    /// # Errors
    /// [`FilterError`] on shape mismatch.
    pub(crate) fn run_simd(
        &mut self,
        planes: &mut [&mut [f32]],
        range: Range<usize>,
    ) -> Result<(), FilterError> {
        self.simd.process(planes, range)
    }

    /// Processes `range` through the public `Biquad` entry.
    ///
    /// # Errors
    /// [`FilterError`] on shape mismatch.
    pub(crate) fn run_entry(
        &mut self,
        planes: &mut [&mut [f32]],
        range: Range<usize>,
    ) -> Result<(), FilterError> {
        self.entry.process(planes, range)
    }
}

#[cfg(feature = "spectrum")]
mod fft {
    use kithara_bufpool::{HasPool, PoolRegion};

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    use crate::backend::accelerate::{Dft as TargetDft, Work as TargetWork};
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    use crate::backend::spectrum::{Dft as TargetDft, Work as TargetWork};
    use crate::{
        backend::route::{route, table},
        spectrum::{Fft, FftLen, Spectrum, SpectrumError, hann},
    };

    fn forward_target(
        dft: &TargetDft,
        work: &mut TargetWork,
        window: &[f32],
        frame: &[f32],
        bins: [&mut [f32]; 2],
    ) -> Result<(), SpectrumError> {
        let (signal, padding) = work
            .input_mut()
            .split_at_mut_checked(frame.len())
            .ok_or(SpectrumError::Shape)?;
        let _ = route!(table::multiply => (frame, window, signal));
        padding.fill(0.0);
        dft.forward(work, bins)
    }

    macro_rules! define_fft_runner {
        ($vis:vis) => {
            /// Prepared stateful DFT runner sharing one signature across available target forms and `entry`.
            $vis struct FftRunner {
                dft: TargetDft,
                work: TargetWork,
                window: Box<[f32]>,
                entry_fft: Fft,
                entry_spectrum: Spectrum,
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
                    let window = hann(len, TargetDft::WINDOW_SCALE);
                    Ok(Self {
                        dft,
                        work,
                        window,
                        entry_fft,
                        entry_spectrum,
                    })
                }
            }
        };
    }

    #[cfg(feature = "routes")]
    define_fft_runner!(pub);
    #[cfg(not(feature = "routes"))]
    define_fft_runner!(pub(crate));

    impl FftRunner {
        /// Executes the Apple Accelerate windowed forward DFT.
        ///
        /// # Errors
        /// [`SpectrumError::Shape`] on mismatched frame or bin buffer length.
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        pub(crate) fn run_platform(
            &mut self,
            frame: &[f32],
            bins: [&mut [f32]; 2],
        ) -> Result<(), SpectrumError> {
            forward_target(&self.dft, &mut self.work, &self.window, frame, bins)
        }

        /// Executes the portable `realfft` windowed forward DFT.
        ///
        /// # Errors
        /// [`SpectrumError::Shape`] on mismatched frame or bin buffer length.
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        pub(crate) fn run_simd(
            &mut self,
            frame: &[f32],
            bins: [&mut [f32]; 2],
        ) -> Result<(), SpectrumError> {
            forward_target(&self.dft, &mut self.work, &self.window, frame, bins)
        }

        /// Executes the public `Fft::forward` entry and copies bins out.
        ///
        /// # Errors
        /// [`SpectrumError::Shape`] on mismatched frame or bin buffer length.
        pub(crate) fn run_entry(
            &mut self,
            frame: &[f32],
            [re, im]: [&mut [f32]; 2],
        ) -> Result<(), SpectrumError> {
            self.entry_fft.forward(frame, &mut self.entry_spectrum)?;
            if re.len() != self.entry_spectrum.re().len()
                || im.len() != self.entry_spectrum.im().len()
            {
                return Err(SpectrumError::Shape);
            }
            re.copy_from_slice(self.entry_spectrum.re());
            im.copy_from_slice(self.entry_spectrum.im());
            Ok(())
        }
    }
}

#[cfg(feature = "spectrum")]
pub(crate) use fft::FftRunner;
