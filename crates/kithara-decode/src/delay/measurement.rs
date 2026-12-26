use std::{num::NonZeroU32, ops::RangeInclusive};

use super::DelayReason;

/// Mono PCM starting at the original encoded head, before gapless trimming.
pub(super) struct DelayHead {
    pub(super) samples: Vec<f32>,
    pub(super) sample_rate: NonZeroU32,
    pub(super) rebase_frames: u64,
}

/// Compare two raw heads. The anchor's known delay restores the common content clock.
///
/// # Errors
/// Returns the reason the heads cannot establish a delay within the profile bound.
pub(super) fn measure(
    playing: &DelayHead,
    anchor: &DelayHead,
    anchor_delay: u64,
    bound: u64,
) -> Result<u64, DelayReason> {
    if playing.sample_rate != anchor.sample_rate {
        return Err(DelayReason::DifferentRates);
    }
    let anchor_delay = anchor_delay
        .checked_sub(anchor.rebase_frames)
        .ok_or(DelayReason::OutsideBound)?;
    let bound = bound
        .checked_sub(playing.rebase_frames)
        .ok_or(DelayReason::OutsideBound)?;
    let lag = relative_lag(&playing.samples, &anchor.samples, anchor_delay, bound)?;
    let delay = i128::from(anchor_delay) + i128::from(lag);
    let delay = u64::try_from(delay).map_err(|_| DelayReason::OutsideBound)?;
    tracing::debug!(
        relative_delay = delay,
        bound,
        playing_rebase = playing.rebase_frames,
        anchor_rebase = anchor.rebase_frames,
        anchor_delay,
        "encoder delay head comparison"
    );
    if delay > bound {
        return Err(DelayReason::OutsideBound);
    }
    delay
        .checked_add(playing.rebase_frames)
        .ok_or(DelayReason::OutsideBound)
}

fn relative_lag(
    playing: &[f32],
    anchor: &[f32],
    anchor_delay: u64,
    bound: u64,
) -> Result<i64, DelayReason> {
    let onset = |samples: &[f32]| samples.iter().position(|sample| sample.abs() > 0.001);
    let playing_onset = onset(playing).ok_or(DelayReason::SilentHead)?;
    let anchor_start = usize::try_from(anchor_delay).map_err(|_| DelayReason::ShortHead)?;
    let anchor_tail = anchor.get(anchor_start..).ok_or(DelayReason::ShortHead)?;
    let anchor_onset = anchor_start
        .checked_add(onset(anchor_tail).ok_or(DelayReason::SilentHead)?)
        .ok_or(DelayReason::ShortHead)?;
    let playing_at = i64::try_from(playing_onset).map_err(|_| DelayReason::ShortHead)?;
    let anchor_at = i64::try_from(anchor_onset).map_err(|_| DelayReason::ShortHead)?;
    let coarse = playing_at - anchor_at;
    let reference = anchor
        .get(anchor_onset..anchor_onset + 4_096)
        .ok_or(DelayReason::ShortHead)?;
    let anchor_delay_i64 = i64::try_from(anchor_delay).map_err(|_| DelayReason::OutsideBound)?;
    let bound_i64 = i64::try_from(bound).map_err(|_| DelayReason::OutsideBound)?;
    let ranges = search_ranges(anchor_delay_i64, bound_i64, coarse);
    refine(playing, reference, anchor_at, ranges)
}

fn search_ranges(anchor_delay: i64, bound: i64, coarse: i64) -> [Option<RangeInclusive<i64>>; 2] {
    let in_bound = -anchor_delay..=(bound - anchor_delay);
    let near_onset = coarse.saturating_sub(1_024)..=coarse.saturating_add(1_024);
    if *near_onset.start() <= in_bound.end().saturating_add(1)
        && near_onset.end().saturating_add(1) >= *in_bound.start()
    {
        let merged =
            (*in_bound.start()).min(*near_onset.start())..=(*in_bound.end()).max(*near_onset.end());
        [Some(merged), None]
    } else {
        [Some(in_bound), Some(near_onset)]
    }
}

fn refine(
    playing: &[f32],
    reference: &[f32],
    anchor_at: i64,
    ranges: [Option<RangeInclusive<i64>>; 2],
) -> Result<i64, DelayReason> {
    let max_start = playing
        .len()
        .checked_sub(reference.len())
        .ok_or(DelayReason::ShortHead)?;
    let max_start = i64::try_from(max_start).map_err(|_| DelayReason::ShortHead)?;
    let min_lag = -anchor_at;
    let max_lag = max_start - anchor_at;
    let reference_energy: f64 = reference
        .iter()
        .map(|sample| f64::from(*sample).powi(2))
        .sum();
    let mut best = None;
    for range in ranges.into_iter().flatten() {
        let (range_start, range_end) = range.into_inner();
        for lag in range_start.max(min_lag)..=range_end.min(max_lag) {
            let Some(start) = anchor_at
                .checked_add(lag)
                .and_then(|start| usize::try_from(start).ok())
            else {
                continue;
            };
            let Some(window) = start
                .checked_add(reference.len())
                .and_then(|end| playing.get(start..end))
            else {
                continue;
            };
            let (dot, energy) = dot_energy(reference, window);
            let scale = (reference_energy * energy).sqrt();
            if scale == 0.0 || !scale.is_finite() {
                continue;
            }
            let correlation = dot / scale;
            if best.is_none_or(|(peak, _)| correlation > peak) {
                best = Some((correlation, lag));
            }
        }
    }
    let (correlation, lag) = best.ok_or(DelayReason::ShortHead)?;
    if correlation < 0.5 {
        return Err(DelayReason::Uncorrelated);
    }
    Ok(lag)
}

/// Finite f32 products are exact in f64, so ordered sums retain FMA precision.
fn dot_energy(reference: &[f32], window: &[f32]) -> (f64, f64) {
    let dot = reference
        .iter()
        .zip(window)
        .map(|(a, v)| f64::from(*a) * f64::from(*v))
        .sum();
    let energy = window.iter().map(|v| f64::from(*v).powi(2)).sum();
    (dot, energy)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::dot_energy;

    #[kithara::test]
    fn widened_products_keep_fused_correlation_precision() {
        let mut state = 1_u32;
        let mut sample = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f32::from_bits(state & 0xff7f_ffff)
        };
        let reference: Vec<_> = (0..4_096).map(|_| sample()).collect();
        let playing: Vec<_> = (0..4_104).map(|_| sample()).collect();
        for window in playing.windows(reference.len()) {
            let expected =
                reference
                    .iter()
                    .zip(window)
                    .fold((0.0, 0.0), |(dot, energy), (a, v)| {
                        let a = f64::from(*a);
                        let v = f64::from(*v);
                        (f64::mul_add(a, v, dot), f64::mul_add(v, v, energy))
                    });
            assert_eq!(dot_energy(&reference, window), expected);
        }
    }
}
