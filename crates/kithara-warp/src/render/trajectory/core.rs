use std::num::{NonZeroU32, NonZeroU128};

use kithara_signal::{ExponentialApproach, Ratio};
use kithara_stretch::ElasticError;
use kithara_sync::SpeedCurve;
use num_traits::ToPrimitive;

use super::{Phase, Trajectory};

/// Rounds a source ratio onto the Q32 lattice after confirming a whole frame.
#[must_use]
pub(in crate::render) fn on_lattice(ratio: Ratio) -> Option<Ratio> {
    ratio.source_frame()?;
    ratio.nearest_q32()
}

/// Decodes a precise analytic speed into a reduced ratio.
fn precise_speed_ratio(value: f64) -> Result<Ratio, ElasticError> {
    check_precise_speed(value)?;
    Ratio::try_from(value).map_err(|()| ElasticError::SampleCountOverflow)
}

/// Converts a ratio into an observable `f32` speed.
fn ratio_to_f32(ratio: Ratio) -> Result<f32, ElasticError> {
    ratio
        .as_f64()
        .and_then(|value| value.to_f32())
        .ok_or(ElasticError::SampleCountOverflow)
}

/// Decodes a finite playback speed into a reduced ratio.
pub(super) fn speed_ratio(value: f32) -> Result<Ratio, ElasticError> {
    if !value.is_finite() || !(kithara_sync::MIN_SPEED..=4.0).contains(&value) {
        return Err(ElasticError::InvalidRate(f64::from(value)));
    }
    Ratio::try_from(f64::from(value)).map_err(|()| ElasticError::SampleCountOverflow)
}

fn check_approach_steps(steps: &[(u64, ExponentialApproach)]) -> Result<(), ElasticError> {
    if steps.first().is_none_or(|(frame, _)| *frame != 0)
        || steps.windows(2).any(|pair| pair[0].0 >= pair[1].0)
    {
        return Err(ElasticError::EnginePreparation(
            "analytic segments must start at zero and be strictly ordered",
        ));
    }
    for (_, curve) in steps {
        check_precise_speed(curve.initial())?;
        check_precise_speed(curve.target())?;
    }
    Ok(())
}

fn check_curve(curve: &SpeedCurve) -> Result<(), ElasticError> {
    match curve {
        SpeedCurve::Constant(speed) | SpeedCurve::Ramp { to: speed, .. } => {
            speed_ratio(*speed)?;
        }
        SpeedCurve::Approach(curve) => {
            check_precise_speed(curve.initial())?;
            check_precise_speed(curve.target())?;
        }
        SpeedCurve::ApproachSteps(steps) => check_approach_steps(steps)?,
        SpeedCurve::Steps(steps) => check_speed_steps(steps)?,
    }
    Ok(())
}

fn check_precise_speed(value: f64) -> Result<(), ElasticError> {
    if !value.is_finite() || !(f64::from(kithara_sync::MIN_SPEED)..=4.0).contains(&value) {
        return Err(ElasticError::InvalidRate(value));
    }
    Ok(())
}

fn check_speed_steps(steps: &[(u64, f32)]) -> Result<(), ElasticError> {
    if steps.is_empty() || steps.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
        return Err(ElasticError::EnginePreparation(
            "speed steps must be nonempty and strictly ordered",
        ));
    }
    for (_, speed) in steps {
        speed_ratio(*speed)?;
    }
    Ok(())
}

impl Trajectory {
    /// Starts a speed law without an observed source phase.
    #[must_use]
    pub fn new(speed: f32) -> Self {
        Self {
            curve: SpeedCurve::Constant(speed),
            origin_speed: Ratio::ONE,
            speed_bounds: (speed, speed),
            elapsed: 0,
            position: None,
            curve_origin: None,
        }
    }

    pub(super) fn approach_at(&self, frame: u64) -> Option<(ExponentialApproach, u64)> {
        match &self.curve {
            SpeedCurve::Approach(curve) => Some((*curve, 0)),
            SpeedCurve::ApproachSteps(steps) => steps
                .get(
                    steps
                        .partition_point(|(at, _)| *at <= frame)
                        .checked_sub(1)?,
                )
                .map(|(at, curve)| (*curve, *at)),
            _ => None,
        }
    }

    pub(in crate::render) fn constant_unity(&self) -> bool {
        self.unity_interval()
            && !match &self.curve {
                SpeedCurve::Steps(steps) => {
                    steps.last().is_some_and(|(frame, _)| *frame > self.elapsed)
                }
                SpeedCurve::ApproachSteps(steps) => {
                    steps.last().is_some_and(|(frame, _)| *frame > self.elapsed)
                }
                _ => false,
            }
    }

    /// Output frames until the next step of a stepped law.
    pub(in crate::render) fn frames_to_step(&self) -> Option<u64> {
        let SpeedCurve::Steps(steps) = &self.curve else {
            return None;
        };
        steps
            .get(steps.partition_point(|(frame, _)| *frame <= self.elapsed))
            .map(|(frame, _)| *frame - self.elapsed)
    }

    /// Whether the law keeps its current speed on every later output frame.
    pub(in crate::render) fn holds_speed(&self) -> bool {
        match &self.curve {
            SpeedCurve::Constant(_) => true,
            SpeedCurve::Steps(_) => self.frames_to_step().is_none(),
            SpeedCurve::Ramp { frames, .. } => self.elapsed >= frames.get(),
            SpeedCurve::Approach(_) | SpeedCurve::ApproachSteps(_) => false,
        }
    }

    pub(in crate::render) fn output_limit<T: Ord + TryFrom<u64>>(&self, budget: T) -> T {
        let next = match &self.curve {
            SpeedCurve::Steps(steps) => steps
                .get(steps.partition_point(|(frame, _)| *frame <= self.elapsed))
                .map(|(frame, _)| *frame),
            SpeedCurve::ApproachSteps(steps) => steps
                .get(steps.partition_point(|(frame, _)| *frame <= self.elapsed))
                .map(|(frame, _)| *frame),
            SpeedCurve::Ramp { frames, .. } if self.elapsed < frames.get() => Some(frames.get()),
            _ => None,
        };
        match next.and_then(|next| T::try_from(next - self.elapsed).ok()) {
            Some(next) => budget.min(next),
            None => budget,
        }
    }

    pub(in crate::render) fn passthrough_speed(&self, speed: f32) -> bool {
        match self.approach_at(self.elapsed) {
            Some((curve, _)) => curve.initial() == 1.0 && curve.target() == 1.0,
            None => (speed - 1.0).abs() <= f32::EPSILON,
        }
    }

    /// Replaces the speed law with the renderer's inherited speed and Q32 phase policy.
    ///
    /// # Errors
    /// Rejects an invalid law or an unrepresentable source coordinate.
    pub fn replace(&mut self, curve: SpeedCurve) -> Result<f32, ElasticError> {
        check_curve(&curve)?;
        let origin_speed = match &self.curve {
            SpeedCurve::Approach(_) | SpeedCurve::ApproachSteps(_) => self.speed_at()?,
            _ => speed_ratio(ratio_to_f32(self.speed_at()?)?)?,
        };
        let speed_bounds = compute_speed_bounds(origin_speed, &curve)?;
        let position = match self.position {
            Some(position) => Some(
                position
                    .on_lattice()
                    .ok_or(ElasticError::SampleCountOverflow)?,
            ),
            None => None,
        };
        let previous = std::mem::replace(&mut self.curve, curve);
        let previous_origin = self.origin_speed;
        let previous_bounds = self.speed_bounds;
        let previous_elapsed = self.elapsed;
        let previous_position = self.position;
        let previous_curve_origin = self.curve_origin;
        self.origin_speed = origin_speed;
        self.speed_bounds = speed_bounds;
        self.position = position;
        self.curve_origin = position
            .and_then(Phase::ratio)
            .map(|position| (position, 0));
        self.elapsed = 0;
        let result = self.speed_at().and_then(ratio_to_f32).and_then(|speed| {
            let frames = match &self.curve {
                SpeedCurve::Ramp { frames, .. } => frames.get(),
                _ => 1,
            };
            self.source_span(0, NonZeroU32::MIN, frames)?;
            Ok(speed)
        });
        if result.is_err() {
            self.curve = previous;
            self.origin_speed = previous_origin;
            self.speed_bounds = previous_bounds;
            self.elapsed = previous_elapsed;
            self.position = previous_position;
            self.curve_origin = previous_curve_origin;
        }
        result
    }

    pub(in crate::render) fn requires_quanta(&self) -> bool {
        !matches!(&self.curve, SpeedCurve::Constant(_))
    }

    pub(in crate::render) fn speed(&self) -> Result<f32, ElasticError> {
        ratio_to_f32(self.speed_at()?)
    }

    pub(super) fn speed_at(&self) -> Result<Ratio, ElasticError> {
        match &self.curve {
            SpeedCurve::Constant(speed) => speed_ratio(*speed),
            SpeedCurve::Approach(_) | SpeedCurve::ApproachSteps(_) => {
                let (curve, start) =
                    self.approach_at(self.elapsed)
                        .ok_or(ElasticError::EnginePreparation(
                            "analytic speed has no current segment",
                        ))?;
                (self.elapsed - start)
                    .to_f64()
                    .and_then(|elapsed| curve.rate_at(elapsed))
                    .ok_or(ElasticError::SampleCountOverflow)
                    .and_then(precise_speed_ratio)
            }
            SpeedCurve::Steps(steps) => steps
                [..steps.partition_point(|(frame, _)| *frame <= self.elapsed)]
                .last()
                .map_or(Ok(self.origin_speed), |(_, speed)| speed_ratio(*speed)),
            SpeedCurve::Ramp { to, frames } => {
                let target = speed_ratio(*to)?;
                if self.elapsed >= frames.get() {
                    return Ok(target);
                }
                let elapsed = self.elapsed.min(frames.get());
                let denominator =
                    Ratio::common(self.origin_speed.denominator(), target.denominator())
                        .and_then(|common| {
                            NonZeroU128::new(common.get().checked_mul(u128::from(frames.get()))?)
                        })
                        .ok_or(ElasticError::SampleCountOverflow)?;
                let numerator = self
                    .origin_speed
                    .at(denominator)
                    .and_then(|origin| origin.checked_mul(u128::from(frames.get() - elapsed)))
                    .and_then(|origin| {
                        target
                            .at(denominator)
                            .and_then(|target| target.checked_mul(u128::from(elapsed)))
                            .and_then(|target| origin.checked_add(target))
                    })
                    .and_then(|total| total.checked_div(u128::from(frames.get())))
                    .ok_or(ElasticError::SampleCountOverflow)?;
                Ratio::new(numerator, denominator).ok_or(ElasticError::SampleCountOverflow)
            }
        }
    }

    pub(in crate::render) const fn speed_bounds(&self) -> (f32, f32) {
        let _ = self.origin_speed;
        self.speed_bounds
    }

    pub(in crate::render) fn unity_interval(&self) -> bool {
        !matches!(&self.curve, SpeedCurve::Ramp { frames, .. } if self.elapsed < frames.get())
            && self.passthrough_speed(1.0)
            && self.speed().is_ok_and(|speed| speed == 1.0)
    }
}

fn approach_bounds(curve: &ExponentialApproach) -> Result<(f32, f32), ElasticError> {
    let initial = curve
        .initial()
        .to_f32()
        .ok_or(ElasticError::SampleCountOverflow)?;
    let target = curve
        .target()
        .to_f32()
        .ok_or(ElasticError::SampleCountOverflow)?;
    Ok((initial.min(target), initial.max(target)))
}

fn compute_speed_bounds(
    origin_speed: Ratio,
    curve: &SpeedCurve,
) -> Result<(f32, f32), ElasticError> {
    let origin = ratio_to_f32(origin_speed)?;
    Ok(match curve {
        SpeedCurve::Constant(speed) => (*speed, *speed),
        SpeedCurve::Approach(curve) => approach_bounds(curve)?,
        SpeedCurve::ApproachSteps(steps) => steps.iter().try_fold(
            (origin, origin),
            |(minimum, maximum), (_, curve)| -> Result<_, ElasticError> {
                let (low, high) = approach_bounds(curve)?;
                Ok((minimum.min(low), maximum.max(high)))
            },
        )?,
        SpeedCurve::Ramp { to, .. } => (origin.min(*to), origin.max(*to)),
        SpeedCurve::Steps(steps) => steps
            .iter()
            .fold((origin, origin), |(minimum, maximum), (_, speed)| {
                (minimum.min(*speed), maximum.max(*speed))
            }),
    })
}
