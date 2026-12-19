use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use num_traits::ToPrimitive;
use realfft::{
    ComplexToReal, ComplexToRealEven, RealToComplex, RealToComplexEven, num_complex::Complex,
};
use rustfft::FftPlanner;

use crate::spectrum::{FftLen, SpectrumError};

/// realfft's even-length real FFT, planned once per length.
pub(crate) struct Dft {
    forward: RealToComplexEven<f32>,
    inverse: ComplexToRealEven<f32>,
}

/// The windowed frame, the complex bins and the scratch the FFT writes
/// through.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, vis = "pub(crate)")]
pub(crate) struct Work {
    /// the frame the next `forward` transforms
    #[field(get_mut, deref = "[f32]")]
    input: SampleBuffer,
    output: Box<[Complex<f32>]>,
    scratch: Box<[Complex<f32>]>,
}

impl TryFrom<FftLen> for Dft {
    type Error = SpectrumError;

    fn try_from(len: FftLen) -> Result<Self, Self::Error> {
        let mut planner = FftPlanner::new();
        Ok(Self {
            forward: RealToComplexEven::new(len.get(), &mut planner),
            inverse: ComplexToRealEven::new(len.get(), &mut planner),
        })
    }
}

impl Dft {
    /// realfft leaves its output unscaled, so the window keeps unit gain.
    pub(crate) const WINDOW_SCALE: f32 = 1.0;

    /// Bins `0..=N/2` of the work's frame into `re` and `im`; realfft uses
    /// the frame as scratch and leaves it unspecified.
    pub(crate) fn forward(
        &self,
        work: &mut Work,
        [re, im]: [&mut [f32]; 2],
    ) -> Result<(), SpectrumError> {
        let Work {
            input,
            output,
            scratch,
        } = work;
        self.forward
            .process_with_scratch(input, output, scratch)
            .map_err(|_| SpectrumError::Shape)?;
        for ((bin, re), im) in output.iter().zip(re.iter_mut()).zip(im.iter_mut()) {
            *re = bin.re;
            *im = bin.im;
        }
        Ok(())
    }

    /// Samples of the unscaled bins in `re` and `im`.
    /// realfft leaves the inverse unscaled, so this divides by `N`.
    ///
    /// # Errors
    /// [`SpectrumError::Shape`] when a plane length does not match the DFT.
    pub(crate) fn inverse(
        &self,
        work: &mut Work,
        [re, im]: [&[f32]; 2],
        output: &mut [f32],
    ) -> Result<(), SpectrumError> {
        let bins = self.forward.complex_len();
        let len = self.forward.len();
        if re.len() != bins || im.len() != bins || output.len() != len {
            return Err(SpectrumError::Shape);
        }
        let Work {
            output: bins_out,
            scratch,
            ..
        } = work;
        for ((bin, re), im) in bins_out.iter_mut().zip(re).zip(im) {
            *bin = Complex { re: *re, im: *im };
        }
        if let Some(dc) = bins_out.first_mut() {
            dc.im = 0.0;
        }
        if let Some(nyquist) = bins_out.last_mut() {
            nyquist.im = 0.0;
        }
        self.inverse
            .process_with_scratch(bins_out, output, scratch)
            .map_err(|_| SpectrumError::Shape)?;
        let scale = 1.0 / len.to_f32().unwrap_or(f32::NAN);
        for sample in output.iter_mut() {
            *sample *= scale;
        }
        Ok(())
    }

    /// The frame plane comes from `pools`; the complex planes are realfft's
    /// own.
    pub(crate) fn work<S>(&self, pools: &PoolRegion<S>) -> Result<Work, PoolError>
    where
        S: HasPool<f32>,
    {
        let scratch_len = self
            .forward
            .get_scratch_len()
            .max(self.inverse.get_scratch_len());
        let mut scratch = self.forward.make_scratch_vec();
        scratch.resize(scratch_len, Complex::new(0.0, 0.0));
        Ok(Work {
            input: pools.get_with_len::<f32>(self.forward.len())?,
            output: self.forward.make_output_vec().into_boxed_slice(),
            scratch: scratch.into_boxed_slice(),
        })
    }
}
