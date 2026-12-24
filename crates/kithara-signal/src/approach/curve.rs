use num_traits::ToPrimitive;
use ordered_float::NotNan;

/// A positive rate approaching a target with an exponential time constant.
///
/// The time constant and elapsed inputs use the same units. A zero time
/// constant selects the target immediately. Evaluation rejects invalid times
/// and results outside the finite nonnegative range.
///
/// A resumed approach is the same course entered after a whole number of
/// elapsed units, so its evaluation continues the original course exactly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ExponentialApproach {
    initial: NotNan<f64>,
    target: NotNan<f64>,
    time_constant: NotNan<f64>,
    phase: u64,
}

impl ExponentialApproach {
    #[must_use]
    pub fn new(initial: f64, target: f64, time_constant: f64) -> Option<Self> {
        if !initial.is_finite()
            || initial <= 0.0
            || !target.is_finite()
            || target <= 0.0
            || !time_constant.is_finite()
            || time_constant < 0.0
        {
            return None;
        }
        Some(Self {
            initial: NotNan::new(initial).ok()?,
            target: NotNan::new(target).ok()?,
            time_constant: NotNan::new(time_constant).ok()?,
            phase: 0,
        })
    }

    #[must_use]
    pub fn advance(self, elapsed: f64) -> Option<f64> {
        self.advance_between(0.0, elapsed)
    }

    /// Integrates an interval without subtracting large absolute advances.
    #[must_use]
    pub fn advance_between(self, start: f64, end: f64) -> Option<f64> {
        if !start.is_finite() || start < 0.0 || !end.is_finite() || end < start {
            return None;
        }
        self.advance_over(start, end - start)
    }

    /// Integrates a duration separately from its finite nonnegative start time.
    ///
    /// Keeping the duration separate preserves intervals smaller than the
    /// representable spacing of large absolute times.
    #[must_use]
    pub fn advance_over(self, start: f64, elapsed: f64) -> Option<f64> {
        if !start.is_finite() || start < 0.0 || !elapsed.is_finite() || elapsed < 0.0 {
            return None;
        }
        let advance = if elapsed == 0.0 {
            0.0
        } else if self.time_constant() == 0.0 || self.initial() == self.target() {
            self.target() * elapsed
        } else {
            let start = start + self.phase.to_f64()?;
            self.target() * elapsed
                + (-start / self.time_constant()).exp() * self.transient_advance(elapsed)?
        };
        (advance.is_finite() && advance >= 0.0).then_some(advance)
    }

    #[must_use]
    pub(crate) const fn course(self) -> Self {
        Self { phase: 0, ..self }
    }

    #[must_use]
    pub fn initial(self) -> f64 {
        self.initial.into_inner()
    }

    #[must_use]
    pub fn phase(self) -> u64 {
        self.phase
    }

    #[must_use]
    pub fn rate_at(self, elapsed: f64) -> Option<f64> {
        if !elapsed.is_finite() || elapsed < 0.0 {
            return None;
        }
        let elapsed = elapsed + self.phase.to_f64()?;
        let rate = if self.time_constant() == 0.0 {
            self.target()
        } else if self.initial() < self.target() {
            self.initial()
                - (self.target() - self.initial()) * (-elapsed / self.time_constant()).exp_m1()
        } else {
            self.target()
                + (self.initial() - self.target()) * (-elapsed / self.time_constant()).exp()
        };
        (rate.is_finite() && rate > 0.0).then_some(rate)
    }

    /// The same course entered `elapsed` units later.
    ///
    /// A constant-rate course still carries its phase to anchor rounding.
    /// A resumed course matches the original source coordinates frame for frame.
    #[must_use]
    pub fn resumed(self, elapsed: u64) -> Option<Self> {
        Some(Self {
            phase: self.phase.checked_add(elapsed)?,
            ..self
        })
    }

    #[must_use]
    pub fn scaled(self, factor: f64) -> Option<Self> {
        if !factor.is_finite() || factor <= 0.0 {
            return None;
        }
        Some(Self {
            phase: self.phase,
            ..Self::new(
                self.initial() * factor,
                self.target() * factor,
                self.time_constant(),
            )?
        })
    }

    #[must_use]
    pub fn target(self) -> f64 {
        self.target.into_inner()
    }

    #[must_use]
    pub fn time_constant(self) -> f64 {
        self.time_constant.into_inner()
    }

    pub(crate) fn transient_advance(self, elapsed: f64) -> Option<f64> {
        if !elapsed.is_finite() || elapsed < 0.0 {
            return None;
        }
        let advance =
            if elapsed == 0.0 || self.time_constant() == 0.0 || self.initial() == self.target() {
                0.0
            } else {
                (self.initial() - self.target())
                    * (-self.time_constant() * (-elapsed / self.time_constant()).exp_m1())
            };
        advance.is_finite().then_some(advance)
    }
}
