use std::num::NonZeroU32;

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
    let onset = |samples: &[f32]| samples.iter().position(|sample| sample.abs() > 0.001);
    let playing_onset = onset(&playing.samples).ok_or(DelayReason::SilentHead)?;
    let anchor_onset = onset(&anchor.samples).ok_or(DelayReason::SilentHead)?;
    let playing_at = i64::try_from(playing_onset).map_err(|_| DelayReason::ShortHead)?;
    let anchor_at = i64::try_from(anchor_onset).map_err(|_| DelayReason::ShortHead)?;
    let coarse = playing_at - anchor_at;
    let reference = anchor
        .samples
        .get(anchor_onset..anchor_onset + 4_096)
        .ok_or(DelayReason::ShortHead)?;
    let lag = refine(&playing.samples, reference, anchor_at, coarse)?;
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

fn refine(
    playing: &[f32],
    reference: &[f32],
    anchor_at: i64,
    coarse: i64,
) -> Result<i64, DelayReason> {
    let reference_energy: f64 = reference
        .iter()
        .map(|sample| f64::from(*sample).powi(2))
        .sum();
    let mut best = None;
    for lag in coarse.saturating_sub(1_024)..=coarse.saturating_add(1_024) {
        let Some(start) = anchor_at
            .checked_add(lag)
            .and_then(|start| usize::try_from(start).ok())
        else {
            continue;
        };
        let Some(window) = playing.get(start..start + reference.len()) else {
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
