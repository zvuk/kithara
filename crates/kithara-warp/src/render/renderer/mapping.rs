use std::num::{NonZeroU32, NonZeroU128};

use kithara_bufpool::HasPool;
use kithara_signal::{Ratio, SourceSpan};
use kithara_stretch::ElasticError;

use super::core::WarpRenderer;

pub(super) fn fraction(position: (u128, NonZeroU128)) -> Option<Ratio> {
    Ratio::new(position.0, position.1)
}

pub(super) fn source_demand(span: SourceSpan, start: u64) -> Result<usize, ElasticError> {
    let (numerator, denominator) = span
        .source_ratio_at(span.output_frames())
        .ok_or(ElasticError::SampleCountOverflow)?;
    u64::try_from(numerator.div_ceil(denominator.get()))
        .ok()
        .map(|end| end.saturating_sub(start))
        .and_then(|frames| usize::try_from(frames).ok())
        .ok_or(ElasticError::SampleCountOverflow)
}

pub(in crate::render) fn span_speed(span: SourceSpan, frame: u64) -> Result<f64, ElasticError> {
    let first = span.source_ratio_at(frame).and_then(fraction);
    let next = frame
        .checked_add(1)
        .and_then(|frame| span.source_ratio_at(frame))
        .and_then(fraction);
    first
        .zip(next)
        .and_then(|(first, next)| next.checked_sub(first))
        .and_then(Ratio::as_f64)
        .ok_or(ElasticError::SampleCountOverflow)
}

fn correction_stages(low: f64, high: f64) -> Result<usize, ElasticError> {
    let mut pitch = high;
    let mut slow_stages = 1;
    while pitch > 4.0 {
        pitch /= 4.0;
        slow_stages += 1;
    }
    let mut pitch = low;
    let mut fast_stages = 1;
    while pitch < 0.25 {
        pitch *= 4.0;
        fast_stages += 1;
    }
    let stages = slow_stages.max(fast_stages);
    if stages > 3 {
        return Err(ElasticError::InvalidPitch(if slow_stages > 3 {
            high
        } else {
            low
        }));
    }
    Ok(stages)
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    pub(in crate::render) fn mapped_frame_speed(
        &self,
        start: u64,
        rate: NonZeroU32,
        frame: u64,
    ) -> Result<f64, ElasticError> {
        let first = fraction(self.trajectory.at_offset(start, rate, frame)?)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let next = fraction(
            self.trajectory.at_offset(
                start,
                rate,
                frame
                    .checked_add(1)
                    .ok_or(ElasticError::SampleCountOverflow)?,
            )?,
        )
        .ok_or(ElasticError::SampleCountOverflow)?;
        next.checked_sub(first)
            .and_then(Ratio::as_f64)
            .ok_or(ElasticError::SampleCountOverflow)
    }

    pub(in crate::render) fn mapping_span(
        &self,
        start: u64,
        rate: NonZeroU32,
        frames: usize,
    ) -> Result<SourceSpan, ElasticError> {
        if !self.requires_staging() {
            return self.trajectory.unity_span(start, rate, frames);
        }
        self.trajectory.span(start, rate, frames)
    }

    pub(in crate::render) fn projection_stages(&self) -> Result<usize, ElasticError> {
        let (slowest, fastest) = self.trajectory.speed_bounds();
        let correction = |speed: f64| self.target_pitch(speed) / speed;
        correction_stages(
            correction(f64::from(fastest)),
            correction(f64::from(slowest)),
        )
    }

    pub(super) fn span_until(
        mapped: SourceSpan,
        end: u64,
    ) -> Result<Option<SourceSpan>, ElasticError> {
        let mut lower = 0;
        let mut upper = mapped.output_frames();
        while lower < upper {
            let middle = lower + (upper - lower).div_ceil(2);
            let endpoint = fraction(
                mapped
                    .source_ratio_at(middle)
                    .ok_or(ElasticError::SampleCountOverflow)?,
            )
            .ok_or(ElasticError::SampleCountOverflow)?;
            let whole = endpoint.numerator() / endpoint.denominator();
            if whole < u128::from(end)
                || (whole == u128::from(end)
                    && endpoint
                        .numerator()
                        .is_multiple_of(endpoint.denominator().get()))
            {
                lower = middle;
            } else {
                upper = middle - 1;
            }
        }
        if lower > 0 {
            return mapped
                .for_output_range(0..lower)
                .map(Some)
                .ok_or(ElasticError::SampleCountOverflow);
        }
        Ok(None)
    }
}
