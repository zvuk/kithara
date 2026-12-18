use std::{collections::BTreeMap, ops::Range};

use kithara_beat::GridBeat;
use kithara_signal::FrameCoverage;
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use super::grid::PlacedStretch;
use crate::{artifact::FitRegion, consts};

pub(crate) struct CentralBarInput<'a> {
    pub(crate) measured: &'a [(u64, GridBeat)],
    pub(crate) stretches: &'a [PlacedStretch],
    pub(crate) downbeats: &'a [(i64, f32)],
    pub(crate) unanalysed: &'a [Range<u64>],
    pub(crate) coverage: &'a RangeSet<u64>,
    pub(crate) regions: &'a [FitRegion],
    pub(crate) origin: u64,
    pub(crate) rate: f64,
}

/// The most common inter-bar spacing in beats, when one spacing strictly dominates.
fn bar_spacing(ordinals: impl Iterator<Item = i64> + Clone) -> Option<i64> {
    let bar = sole_mode(
        ordinals
            .clone()
            .zip(ordinals.skip(1))
            .map(|(from, to)| to - from),
    )?;
    (bar >= consts::MIN_BEATS_PER_BAR).then_some(bar)
}

/// The bar a run of heard bar lines agrees on, as beats per bar and the phase
/// the bar lines take within it, given the beat ordinal each one fell on.
///
/// The bar is the one spacing heard more often than any other, and the phase
/// is the remainder more than half the bar lines share. A detector puts the odd
/// bar line on the wrong beat and skips others; the rest outvote it. A tie on
/// either count proves nothing, so the run states no bar.
pub(crate) fn voted_bar(ordinals: impl Iterator<Item = i64> + Clone) -> Option<(i64, i64)> {
    let bar = bar_spacing(ordinals.clone())?;
    let phase = sole_mode(ordinals.clone().map(|ordinal| ordinal.rem_euclid(bar)))?;
    let (agreeing, votes) = ordinals.fold((0_usize, 0_usize), |(agreeing, votes), ordinal| {
        (
            agreeing + usize::from(ordinal.rem_euclid(bar) == phase),
            votes + 1,
        )
    });
    (2 * agreeing > votes).then_some((bar, phase))
}

/// Confirm that the globally voted 4/4 `phase` has at least one qualifying
/// 16-beat measured window (4 complete consecutive supported bars), returning
/// the starting ordinal of the qualifying window nearest the track's observed
/// source midpoint.
pub(crate) fn central_four(input: &CentralBarInput<'_>, phase: i64) -> Option<i64> {
    let expected = usize::try_from(phase.rem_euclid(4)).ok()?;
    let (Some(first), Some(last)) = (input.measured.first(), input.measured.last()) else {
        return None;
    };
    let track_mid_2x = u128::from(first.0) + u128::from(last.0);

    let mut best_dist = u128::MAX;
    let mut best_start: Option<i64> = None;

    for stretch in input.stretches {
        let slice = &input.measured[stretch.range.clone()];
        for window in slice.windows(consts::CENTRAL_WINDOW_BEATS) {
            if !window_eligible(window, input) {
                continue;
            }
            if window_downbeat_phase(window, input.downbeats) != Some(expected) {
                continue;
            }
            let win_mid_2x =
                u128::from(window[0].0) + u128::from(window[consts::CENTRAL_WINDOW_BEATS - 1].0);
            let dist = win_mid_2x.abs_diff(track_mid_2x);
            let start_ord = window[0].1.ordinal;
            if dist < best_dist
                || (dist == best_dist && best_start.is_none_or(|prev| start_ord < prev))
            {
                best_dist = dist;
                best_start = Some(start_ord);
            }
        }
    }

    best_start
}

fn window_eligible(window: &[(u64, GridBeat)], input: &CentralBarInput<'_>) -> bool {
    let Some(span_beats) = i64::try_from(consts::CENTRAL_WINDOW_BEATS - 1).ok() else {
        return false;
    };
    if window[consts::CENTRAL_WINDOW_BEATS - 1]
        .1
        .ordinal
        .checked_sub(window[0].1.ordinal)
        != Some(span_beats)
    {
        return false;
    }
    let steady = window.iter().all(|(frame, beat)| {
        frame
            .checked_sub(input.origin)
            .and_then(|rel| rel.to_f64())
            .is_some_and(|rel| {
                (rel / input.rate - beat.at).abs() <= consts::STEADY_TOLERANCE_SECONDS
            })
    });
    if !steady {
        return false;
    }
    let Some(end) = window[consts::CENTRAL_WINDOW_BEATS - 1].0.checked_add(1) else {
        return false;
    };
    let span = window[0].0..end;
    if input
        .unanalysed
        .iter()
        .any(|gap| gap.start < span.end && span.start < gap.end)
    {
        return false;
    }
    if !input.coverage.covers(&span) {
        return false;
    }
    !crosses_fit_region_split(input.regions, &span)
}

pub(in crate::artifact) fn crosses_fit_region_split(
    regions: &[FitRegion],
    span: &Range<u64>,
) -> bool {
    regions.windows(2).any(|pair| {
        let low = pair[0].end_frame().min(pair[1].start_frame());
        let high = pair[0].end_frame().max(pair[1].start_frame());
        (span.start < low && low < span.end)
            || (span.start < high && high < span.end)
            || (low < high && low < span.end && span.start < high)
    })
}

fn window_downbeat_phase(window: &[(u64, GridBeat)], downbeats: &[(i64, f32)]) -> Option<usize> {
    let start_ord = window[0].1.ordinal;
    let end_ord = window[consts::CENTRAL_WINDOW_BEATS - 1].1.ordinal;
    let candidate = usize::try_from(start_ord.rem_euclid(4)).ok()?;
    let first_idx = downbeats.partition_point(|&(ord, _)| ord < start_ord);

    let mut counts = [0_usize; consts::FOUR_BEAT_BAR];
    let mut conf_sum = [0.0_f64; consts::FOUR_BEAT_BAR];
    for &(ord, conf) in downbeats.get(first_idx..).unwrap_or_default() {
        if ord > end_ord {
            break;
        }
        let Ok(phase) = usize::try_from(ord.rem_euclid(4)) else {
            continue;
        };
        counts[phase] += 1;
        conf_sum[phase] += f64::from(conf);
    }

    let total: usize = counts.iter().sum();
    let confirms = counts[candidate] >= consts::MIN_BARS_IN_CENTRAL_WINDOW
        && 2 * counts[candidate] > total
        && counts
            .iter()
            .enumerate()
            .all(|(other, &count)| other == candidate || count <= 1)
        && conf_sum[candidate] > conf_sum[(candidate + 2) % consts::FOUR_BEAT_BAR];
    confirms.then_some(candidate)
}

fn sole_mode(values: impl Iterator<Item = i64>) -> Option<i64> {
    let mut counts = BTreeMap::<i64, usize>::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    let most = counts.values().copied().max()?;
    let mut modes = counts.into_iter().filter(|(_, count)| *count == most);
    let (mode, _) = modes.next()?;
    modes.next().is_none().then_some(mode)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{bar_spacing, voted_bar};

    #[kithara::test]
    fn adjacent_downbeats_do_not_state_one_beat_bar() {
        assert_eq!(bar_spacing([0, 1, 2, 3, 4].into_iter()), None);
        assert_eq!(voted_bar([0, 1, 2, 3, 4].into_iter()), None);
    }

    #[kithara::test]
    fn a_bar_line_on_the_wrong_beat_is_outvoted() {
        assert_eq!(
            voted_bar([0, 4, 8, 10, 12, 16, 20].into_iter()),
            Some((4, 0))
        );
    }

    #[kithara::test]
    fn a_skipped_bar_does_not_move_the_bar() {
        assert_eq!(voted_bar([1, 5, 13, 17].into_iter()), Some((4, 1)));
    }

    #[kithara::test]
    fn two_phases_heard_equally_state_no_bar() {
        assert_eq!(voted_bar([0, 4, 10, 14].into_iter()), None);
    }

    #[kithara::test]
    fn one_bar_line_states_no_bar() {
        assert_eq!(voted_bar([4].into_iter()), None);
    }
}
