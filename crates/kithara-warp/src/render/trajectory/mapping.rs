use std::num::{NonZeroU32, NonZeroU128};

use kithara_signal::SourceSpan;
use kithara_stretch::ElasticError;
use kithara_sync::SpeedCurve;

use super::{
    Fraction, Phase, Trajectory,
    core::{div_u128, divisor},
};

fn advance_fraction_linear(
    position: Fraction,
    speed: Fraction,
    frames: u64,
) -> Result<Fraction, ElasticError> {
    let common = position
        .common(speed)
        .ok_or(ElasticError::SampleCountOverflow)?;
    let delta = speed
        .at(common)
        .and_then(|step| step.checked_mul(u128::from(frames)))
        .ok_or(ElasticError::SampleCountOverflow)?;
    let numerator = position
        .at(common)
        .and_then(|base| base.checked_add(delta))
        .ok_or(ElasticError::SampleCountOverflow)?;
    let next = Fraction::new(numerator, common).ok_or(ElasticError::SampleCountOverflow)?;
    let whole = div_u128(next.numerator, next.denominator.get())
        .ok_or(ElasticError::SampleCountOverflow)?;
    u64::try_from(whole).map_err(|_| ElasticError::SampleCountOverflow)?;
    Ok(next)
}

impl Phase {
    pub(super) fn ratio(self) -> Option<Fraction> {
        match self {
            Self::Exact(position) => Some(position),
            Self::Origin { frames, fraction } => Fraction::new(
                (u128::from(frames) << 32) + u128::from(fraction),
                1u128 << 32,
            ),
            Self::Rendered(span) => {
                let (numerator, denominator) = span.source_ratio_at(span.output_frames())?;
                Some(Fraction {
                    numerator,
                    denominator,
                })
            }
        }
    }

    pub(super) fn on_lattice(self) -> Option<Self> {
        let position = self.ratio()?.on_lattice()?;
        let numerator = position.at(1u128 << 32)?;
        Some(Self::Origin {
            frames: u64::try_from(numerator >> 32).ok()?,
            fraction: u32::try_from(numerator & u128::from(u32::MAX)).ok()?,
        })
    }
}

impl Trajectory {
    /// Discards source phase after a discontinuity while retaining the running law.
    pub fn reset(&mut self) {
        self.position = None;
        self.curve_origin = None;
    }

    pub(in crate::render) fn snap_to_frame(&mut self) -> Result<(), ElasticError> {
        if let Some(position) = self.position {
            let position = position.ratio().ok_or(ElasticError::SampleCountOverflow)?;
            let denominator = position.denominator.get();
            let remainder = position.numerator % denominator;
            let frames =
                position.numerator / denominator + u128::from(remainder >= denominator - remainder);
            self.position = Some(Phase::Origin {
                frames: u64::try_from(frames).map_err(|_| ElasticError::SampleCountOverflow)?,
                fraction: 0,
            });
        }
        if self.approach_at(self.elapsed).is_some() {
            self.curve_origin = self
                .position
                .and_then(Phase::ratio)
                .map(|position| (position, self.elapsed));
        }
        Ok(())
    }

    pub(in crate::render) fn unity_span(
        &self,
        start: u64,
        sample_rate: NonZeroU32,
        frames: usize,
    ) -> Result<SourceSpan, ElasticError> {
        let position = self.source_position(start)?;
        SourceSpan::try_from((
            position.numerator,
            position.denominator.get(),
            position.denominator,
            sample_rate,
            u64::try_from(frames).map_err(|_| ElasticError::SampleCountOverflow)?,
        ))
        .ok()
        .ok_or(ElasticError::SampleCountOverflow)
    }

    fn stepped_at_offset(
        &self,
        start: u64,
        steps: &[(u64, f32)],
        offset: u64,
    ) -> Result<(u128, NonZeroU128), ElasticError> {
        let mut position = self.source_position(start)?;
        let mut elapsed = self.elapsed;
        let mut remaining = offset;
        let mut index = steps.partition_point(|(frame, _)| *frame <= elapsed);
        while remaining > 0 {
            let speed = if index == 0 {
                self.origin_speed
            } else {
                Fraction::speed(steps[index - 1].1)?
            };
            let next_frame = steps.get(index).map(|(frame, _)| *frame);
            let piece = next_frame.map_or(remaining, |next| remaining.min(next - elapsed));
            position = advance_fraction_linear(position, speed, piece)?;
            elapsed = elapsed
                .checked_add(piece)
                .ok_or(ElasticError::SampleCountOverflow)?;
            remaining -= piece;
            if next_frame.is_some_and(|next| elapsed == next) {
                index += 1;
            }
        }
        Ok((position.numerator, position.denominator))
    }

    fn fallback_at_offset(
        &self,
        start: u64,
        rate: NonZeroU32,
        offset: u64,
    ) -> Result<(u128, NonZeroU128), ElasticError> {
        let mut cursor = self.clone();
        if offset > 0 {
            cursor.advance_by(start, rate, offset)?;
        }
        if cursor.approach_at(cursor.elapsed).is_some() {
            return cursor
                .approach_span(start, rate, cursor.elapsed, 1)?
                .source_ratio_at(0)
                .ok_or(ElasticError::SampleCountOverflow);
        }
        let position = cursor.source_position(start)?;
        Ok((position.numerator, position.denominator))
    }

    /// Projects an output boundary through the renderer's exact source law.
    ///
    /// # Errors
    /// Returns an error for unrepresentable source or output coordinates.
    pub(in crate::render) fn at_offset(
        &self,
        start: u64,
        rate: NonZeroU32,
        offset: u64,
    ) -> Result<(u128, NonZeroU128), ElasticError> {
        match &self.curve {
            SpeedCurve::Constant(speed) => {
                let mut position = self.source_position(start)?;
                if offset > 0 {
                    position = advance_fraction_linear(position, Fraction::speed(*speed)?, offset)?;
                }
                Ok((position.numerator, position.denominator))
            }
            SpeedCurve::Steps(steps) => self.stepped_at_offset(start, steps, offset),
            SpeedCurve::Approach(_) => {
                let elapsed = self
                    .elapsed
                    .checked_add(offset)
                    .ok_or(ElasticError::SampleCountOverflow)?;
                self.approach_span(start, rate, elapsed, 1)?
                    .source_ratio_at(0)
                    .ok_or(ElasticError::SampleCountOverflow)
            }
            SpeedCurve::ApproachSteps(_) | SpeedCurve::Ramp { .. } => {
                self.fallback_at_offset(start, rate, offset)
            }
        }
    }

    /// Advances the accepted law across its own segment boundaries.
    ///
    /// # Errors
    /// Returns an error for unrepresentable source or output coordinates.
    #[kithara_test_macros::hang_watchdog]
    pub fn advance_by(
        &mut self,
        start: u64,
        rate: NonZeroU32,
        offset: u64,
    ) -> Result<(), ElasticError> {
        let mut remaining = offset;
        while remaining > 0 {
            hang_tick!();
            let frames = self.output_limit(remaining);
            let span = self.source_span(start, rate, frames)?;
            self.advance(span)?;
            remaining -= span.output_frames();
            hang_reset!();
        }
        Ok(())
    }

    pub(in crate::render) fn span(
        &self,
        start: u64,
        sample_rate: NonZeroU32,
        frames: usize,
    ) -> Result<SourceSpan, ElasticError> {
        self.source_span(
            start,
            sample_rate,
            u64::try_from(frames).map_err(|_| ElasticError::SampleCountOverflow)?,
        )
    }

    fn ramp_coefficients(
        &self,
        speed: Fraction,
        common: u128,
        to: f32,
        duration: u64,
    ) -> Result<(u128, u128, i128), ElasticError> {
        let target = Fraction::speed(to)?;
        let basis = self
            .origin_speed
            .common(target)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let delta = i128::try_from(target.at(basis).ok_or(ElasticError::SampleCountOverflow)?)
            .ok()
            .and_then(|target| {
                i128::try_from(self.origin_speed.at(basis)?)
                    .ok()
                    .and_then(|origin| target.checked_sub(origin))
            })
            .ok_or(ElasticError::SampleCountOverflow)?;
        let ramp_denominator = basis
            .checked_mul(u128::from(duration))
            .and_then(|value| value.checked_mul(2))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let denominator = div_u128(common, divisor(common, ramp_denominator))
            .and_then(|value| value.checked_mul(ramp_denominator))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let scaled_delta = delta
            .checked_mul(
                i128::try_from(denominator / ramp_denominator)
                    .map_err(|_| ElasticError::SampleCountOverflow)?,
            )
            .ok_or(ElasticError::SampleCountOverflow)?;
        let step = u128::try_from(
            i128::try_from(
                speed
                    .at(denominator)
                    .ok_or(ElasticError::SampleCountOverflow)?,
            )
            .map_err(|_| ElasticError::SampleCountOverflow)?
            .checked_add(scaled_delta)
            .ok_or(ElasticError::SampleCountOverflow)?,
        )
        .map_err(|_| ElasticError::SampleCountOverflow)?;
        let change = scaled_delta
            .checked_mul(2)
            .ok_or(ElasticError::SampleCountOverflow)?;
        Ok((denominator, step, change))
    }

    pub(super) fn source_span(
        &self,
        start: u64,
        sample_rate: NonZeroU32,
        frames: u64,
    ) -> Result<SourceSpan, ElasticError> {
        if self.approach_at(self.elapsed).is_some() {
            return self.approach_span(start, sample_rate, self.elapsed, self.output_limit(frames));
        }
        let position = self.source_position(start)?;
        let speed = self.speed_at()?;
        let common = position
            .common(speed)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let mut denominator = common;
        let mut step = speed.at(common).ok_or(ElasticError::SampleCountOverflow)?;
        let mut change = 0i128;
        if let SpeedCurve::Ramp {
            to,
            frames: duration,
        } = &self.curve
            && self.elapsed < duration.get()
        {
            (denominator, step, change) =
                self.ramp_coefficients(speed, common, *to, duration.get())?;
        }
        SourceSpan::try_from((
            position
                .at(denominator)
                .ok_or(ElasticError::SampleCountOverflow)?,
            step,
            change,
            NonZeroU128::new(denominator).ok_or(ElasticError::SampleCountOverflow)?,
            sample_rate,
            frames,
        ))
        .ok()
        .ok_or(ElasticError::SampleCountOverflow)
    }

    fn approach_span(
        &self,
        start: u64,
        sample_rate: NonZeroU32,
        elapsed: u64,
        frames: u64,
    ) -> Result<SourceSpan, ElasticError> {
        let (curve, segment) = self
            .approach_at(elapsed)
            .ok_or(ElasticError::EnginePreparation(
                "analytic mapping has no current segment",
            ))?;
        let (origin, basis) = self.curve_origin.map_or_else(
            || {
                self.source_position(start)
                    .map(|position| (position, self.elapsed))
            },
            Ok,
        )?;
        // The origin is recorded inside the segment's course: the course resumes
        // there, so its rounded advance stays on the lattice of the segment
        // start that every other rendering of the same law shares.
        let resumed = basis
            .checked_sub(segment)
            .and_then(|entered| curve.resumed(entered))
            .ok_or(ElasticError::SampleCountOverflow)?;
        SourceSpan::approaching(
            origin.numerator,
            origin.denominator,
            resumed,
            elapsed
                .checked_sub(basis)
                .ok_or(ElasticError::SampleCountOverflow)?,
            sample_rate,
            frames,
        )
        .ok_or(ElasticError::SampleCountOverflow)
    }

    pub(in crate::render) fn advance(&mut self, span: SourceSpan) -> Result<(), ElasticError> {
        let elapsed = self
            .elapsed
            .checked_add(span.output_frames())
            .ok_or(ElasticError::SampleCountOverflow)?;
        let previous_segment = self.approach_at(self.elapsed).map(|(_, segment)| segment);
        let next_segment = self.approach_at(elapsed).map(|(_, segment)| segment);
        if next_segment != previous_segment {
            self.curve_origin =
                span.source_ratio_at(span.output_frames())
                    .map(|(numerator, denominator)| {
                        (
                            Fraction {
                                numerator,
                                denominator,
                            },
                            elapsed,
                        )
                    });
        } else if self.curve_origin.is_none() {
            self.curve_origin = span.source_ratio_at(0).map(|(numerator, denominator)| {
                (
                    Fraction {
                        numerator,
                        denominator,
                    },
                    self.elapsed,
                )
            });
        }
        self.position = Some(Phase::Rendered(span));
        self.elapsed = elapsed;
        Ok(())
    }

    fn source_position(&self, start: u64) -> Result<Fraction, ElasticError> {
        self.position.map_or_else(
            || {
                Ok(Fraction {
                    numerator: u128::from(start),
                    denominator: NonZeroU128::MIN,
                })
            },
            |position| position.ratio().ok_or(ElasticError::SampleCountOverflow),
        )
    }
}
