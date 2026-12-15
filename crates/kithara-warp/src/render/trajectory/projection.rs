use std::{
    cmp::Ordering,
    num::{NonZeroU32, NonZeroU128},
};

use kithara_signal::Ratio;
use kithara_stretch::ElasticError;

use super::{Phase, Trajectory};

impl Trajectory {
    /// Finds the first output boundary reaching an exact source endpoint.
    ///
    /// An inclusive limit bounds the search before the next accepted command.
    ///
    /// # Errors
    /// Returns an error if the source law or output range is unrepresentable.
    #[kithara_test_macros::hang_watchdog]
    pub fn first_at_or_after(
        &self,
        start: u64,
        rate: NonZeroU32,
        endpoint: (u128, NonZeroU128),
        limit: Option<u64>,
    ) -> Result<Option<u64>, ElasticError> {
        let endpoint =
            Ratio::new(endpoint.0, endpoint.1).ok_or(ElasticError::SampleCountOverflow)?;
        let reached = |position: (u128, NonZeroU128)| {
            Ratio::new(position.0, position.1)
                .is_some_and(|position| position.compare(endpoint) != Ordering::Less)
        };
        if reached(self.at_offset(start, rate, 0)?) {
            return Ok(Some(0));
        }
        let maximum = limit.unwrap_or(u64::MAX - self.elapsed);
        let mut trajectory = self.clone();
        let mut cursor = 0;
        let mut upper = 1u64.min(maximum);
        while cursor < maximum {
            hang_tick!();
            let span =
                trajectory.source_span(start, rate, trajectory.output_limit(upper - cursor))?;
            let position = span
                .source_ratio_at(span.output_frames())
                .ok_or(ElasticError::SampleCountOverflow)?;
            if reached(position) {
                let mut lower = 0;
                let mut upper = span.output_frames();
                while upper - lower > 1 {
                    hang_tick!();
                    let middle = lower + (upper - lower) / 2;
                    let position = span
                        .source_ratio_at(middle)
                        .ok_or(ElasticError::SampleCountOverflow)?;
                    if reached(position) {
                        upper = middle;
                    } else {
                        lower = middle;
                    }
                    hang_reset!();
                }
                return cursor
                    .checked_add(upper)
                    .map(Some)
                    .ok_or(ElasticError::SampleCountOverflow);
            }
            trajectory.advance(span)?;
            cursor = cursor
                .checked_add(span.output_frames())
                .ok_or(ElasticError::SampleCountOverflow)?;
            if cursor == upper {
                upper = upper.saturating_mul(2).min(maximum);
            }
            hang_reset!();
        }
        Ok(None)
    }

    /// Aligns an observed source phase while preserving the retained analytic basis.
    ///
    /// # Errors
    /// Returns an error if translating the source basis is unrepresentable.
    pub fn reanchor(
        &mut self,
        start: u64,
        rate: NonZeroU32,
        position: (u128, NonZeroU128),
    ) -> Result<(), ElasticError> {
        let position =
            Ratio::new(position.0, position.1).ok_or(ElasticError::SampleCountOverflow)?;
        let previous = self.at_offset(start, rate, 0)?;
        let previous =
            Ratio::new(previous.0, previous.1).ok_or(ElasticError::SampleCountOverflow)?;
        let origin = self
            .curve_origin
            .map(|(origin, elapsed)| {
                let translated = match position.compare(previous) {
                    Ordering::Less => previous
                        .checked_sub(position)
                        .and_then(|offset| origin.checked_sub(offset)),
                    Ordering::Equal | Ordering::Greater => position
                        .checked_sub(previous)
                        .and_then(|offset| origin.checked_add(offset)),
                };
                translated
                    .map(|origin| (origin, elapsed))
                    .ok_or(ElasticError::SampleCountOverflow)
            })
            .transpose()?;
        self.position = Some(Phase::Exact(position));
        self.curve_origin = origin;
        Ok(())
    }
}
