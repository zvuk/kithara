use std::num::{NonZeroU32, NonZeroUsize};

use num_traits::cast::ToPrimitive;

use super::{RubatoBackend, RubatoConfig, RubatoSample, engine::RubatoEngine};
use crate::{
    Resampler, ResamplerBackend, ResamplerBuildError, ResamplerCapabilities, ResamplerError,
    ResamplerMode, ResamplerProcess, ResamplerSettings,
};

/// Flush and drain use each output plane as scratch for a full Rubato quantum.
/// Only the reported prefix contains valid output frames.
#[non_exhaustive]
pub struct RubatoResampler<T: RubatoSample = f32> {
    channels: NonZeroUsize,
    mode: ResamplerMode,
    config: RubatoConfig,
    inner: RubatoEngine<T>,
    total_in: usize,
    total_out: usize,
    tail: Option<usize>,
}

impl<T: RubatoSample> RubatoResampler<T> {
    pub(super) fn new<S>(
        backend: &'static str,
        config: RubatoConfig,
        settings: &ResamplerSettings<S>,
    ) -> Result<Self, ResamplerBuildError> {
        let ResamplerMode::FixedRatio {
            source_sample_rate,
            target_sample_rate,
        } = settings.mode
        else {
            return Err(ResamplerBuildError::UnsupportedMode {
                backend,
                mode: settings.mode.label(),
            });
        };
        let source_rate = source_sample_rate.get();
        let target_rate = target_sample_rate.get();
        let inner = RubatoEngine::new(
            config,
            settings.quality,
            source_rate,
            target_rate,
            settings.channels,
            settings.options,
        )
        .map_err(|err| ResamplerBuildError::BackendBuild {
            backend,
            detail: err.to_string(),
        })?;
        let mode = ResamplerMode::FixedRatio {
            source_sample_rate: non_zero_rate("source", source_rate)?,
            target_sample_rate: non_zero_rate("target", target_rate)?,
        };
        Ok(Self {
            channels: settings.channels,
            mode,
            config,
            inner,
            total_in: 0,
            total_out: 0,
            tail: None,
        })
    }

    fn ratio(&self) -> f64 {
        self.inner.resample_ratio()
    }
}

impl<T: RubatoSample> Resampler<T> for RubatoResampler<T> {
    fn capabilities(&self) -> ResamplerCapabilities {
        RubatoBackend::with_config(self.config)
            .for_sample::<T>()
            .capabilities()
    }

    fn channels(&self) -> NonZeroUsize {
        self.channels
    }

    fn drain_into_buffer(&mut self, output: &mut [&mut [T]]) -> Result<usize, ResamplerError> {
        let Some(remaining @ 1..) = self.tail else {
            return Ok(0);
        };
        let channels = self.channels.get();
        super::engine::validate_caller_output(output, channels, self.output_frames_next())
            .map_err(process_error)?;
        let input: smallvec::SmallVec<[&[T]; 8]> = std::iter::repeat_n(&[][..], channels).collect();
        let produced = loop {
            let process = self
                .inner
                .process_into_buffer(&input, output, true)
                .map_err(process_error)?;
            if process.second() > 0 {
                break process.second().min(remaining);
            }
        };
        self.tail = Some(remaining - produced);
        self.total_out = self.total_out.saturating_add(produced);
        Ok(produced)
    }

    fn flush_into_buffer(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
    ) -> Result<ResamplerProcess, ResamplerError> {
        if self.tail.is_some() {
            return Err(ResamplerError::InvalidBuffer {
                detail: "Rubato final input was already supplied",
            });
        }
        let frames = input.first().map_or(0, |p| p.len());
        if input.len() != self.channels.get() || input.iter().any(|p| p.len() != frames) {
            return Err(ResamplerError::InvalidBuffer {
                detail: "invalid final Rubato channel shape",
            });
        }
        if frames > self.input_frames_next() {
            return Err(ResamplerError::InvalidBuffer {
                detail: "final Rubato input exceeds the prepared quantum",
            });
        }
        let process = self
            .inner
            .process_into_buffer(input, output, true)
            .map_err(process_error)?;
        self.total_in = self.total_in.saturating_add(process.first());
        let expected = self
            .output_frames_for_input(self.total_in)
            .saturating_add(self.output_delay().saturating_mul(2));
        let produced = process
            .second()
            .min(expected.saturating_sub(self.total_out));
        self.total_out = self.total_out.saturating_add(produced);
        self.tail = Some(expected.saturating_sub(self.total_out));
        Ok(ResamplerProcess::new(process.first(), produced))
    }

    fn mode(&self) -> ResamplerMode {
        self.mode
    }

    fn output_frames_for_input(&self, input_frames: usize) -> usize {
        let Some(input_frames) = input_frames.to_f64() else {
            return usize::MAX;
        };
        crate::traits::ceil_to_frames(input_frames * self.ratio())
    }

    fn output_frames_next(&self) -> usize {
        match (self.tail, self.inner.output_frames_next()) {
            (Some(0), _) => 0,
            (Some(_), 0) => self.output_frames_max(),
            (_, next) => next,
        }
    }

    fn process_into_buffer(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
    ) -> Result<ResamplerProcess, ResamplerError> {
        if self.tail.is_some() {
            return Err(ResamplerError::InvalidBuffer {
                detail: "reset required after final Rubato input",
            });
        }
        let process = self
            .inner
            .process_into_buffer(input, output, false)
            .map_err(process_error)?;
        self.total_in = self.total_in.saturating_add(process.first());
        self.total_out = self.total_out.saturating_add(process.second());
        Ok(process)
    }

    fn reset(&mut self) {
        self.inner.reset();
        self.total_in = 0;
        self.total_out = 0;
        self.tail = None;
    }

    delegate::delegate! {
        to self.inner {
            fn input_frames_max(&self) -> usize;
            fn input_frames_next(&self) -> usize;
            fn output_delay(&self) -> usize;
            fn output_frames_max(&self) -> usize;
        }
    }
}

fn non_zero_rate(
    resource: &'static str,
    sample_rate: u32,
) -> Result<NonZeroU32, ResamplerBuildError> {
    NonZeroU32::new(sample_rate).ok_or(ResamplerBuildError::InvalidSampleRate {
        resource,
        rate: sample_rate,
    })
}

fn process_error(err: rubato::ResampleError) -> ResamplerError {
    ResamplerError::Backend {
        detail: err.to_string(),
        op: "rubato process",
    }
}
