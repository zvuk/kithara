use std::{collections::BTreeMap, ops::Range};

use kithara_beat::GridBeat;
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use super::grid::PlacedStretch;
use crate::{artifact::FitRegion, consts};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct SeamFrame(u64);

pub(in crate::artifact) struct SpanBoundaries {
    gaps: Vec<Range<u64>>,
    seams: Vec<SeamFrame>,
}

impl SpanBoundaries {
    pub(in crate::artifact) fn new(unanalysed: &[Range<u64>], regions: &[FitRegion]) -> Self {
        let mut gaps: Vec<Range<u64>> = unanalysed
            .iter()
            .filter(|gap| gap.start < gap.end)
            .cloned()
            .collect();
        let mut seams: Vec<SeamFrame> = Vec::new();
        for pair in regions.windows(2) {
            let low = pair[0].end_frame().min(pair[1].start_frame());
            let high = pair[0].end_frame().max(pair[1].start_frame());
            if low < high {
                gaps.push(low..high);
            } else {
                seams.push(SeamFrame(low));
            }
        }
        Self::merge_gaps(&mut gaps);
        seams.sort_unstable();
        seams.dedup();
        Self { gaps, seams }
    }

    pub(in crate::artifact) fn blocks(&self, span: &Range<u64>) -> bool {
        if span.start >= span.end {
            return false;
        }
        let gap_idx = self.gaps.partition_point(|r| r.end <= span.start);
        if self.gaps.get(gap_idx).is_some_and(|r| r.start < span.end) {
            return true;
        }
        let seam_idx = self.seams.partition_point(|&x| x.0 <= span.start);
        self.seams.get(seam_idx).is_some_and(|&x| x.0 < span.end)
    }

    pub(in crate::artifact) fn clean(&self, coverage: &RangeSet<u64>, span: &Range<u64>) -> bool {
        let covered = span.is_empty()
            || coverage
                .get(&span.start)
                .is_some_and(|run| span.end <= run.end);
        covered && !self.blocks(span)
    }

    fn merge_gaps(gaps: &mut Vec<Range<u64>>) {
        if gaps.len() <= 1 {
            return;
        }
        gaps.sort_unstable_by_key(|r| (r.start, r.end));
        let mut write = 0_usize;
        for read in 1..gaps.len() {
            if gaps[read].start <= gaps[write].end {
                gaps[write].end = gaps[write].end.max(gaps[read].end);
            } else {
                write += 1;
                gaps[write] = gaps[read].clone();
            }
        }
        gaps.truncate(write + 1);
    }
}

pub(crate) struct CentralBarInput<'a> {
    pub(crate) measured: &'a [(u64, GridBeat)],
    pub(crate) stretches: &'a [PlacedStretch],
    pub(crate) downbeats: &'a [(i64, f32)],
    pub(crate) boundaries: &'a SpanBoundaries,
    pub(crate) coverage: &'a RangeSet<u64>,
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

/// The bar a run of heard bar lines agrees on, as beats per bar and phase.
/// The phase is what the bar lines take within that bar. The input is the
/// distinct beat ordinals those bar lines fell on.
///
/// The bar is the one spacing heard more often than any other, and the phase
/// is the remainder more than half the bar lines share. A detector puts the odd
/// bar line on the wrong beat and skips others; the rest outvote it. A tie on
/// either count proves nothing, so the run states no bar.
pub(crate) fn voted_bar(ordinals: impl Iterator<Item = i64>) -> Option<(i64, i64)> {
    let mut ordinals: Vec<_> = ordinals.collect();
    ordinals.sort_unstable();
    ordinals.dedup();
    let distinct = ordinals.iter().copied();
    let bar = bar_spacing(distinct.clone())?;
    let phase = sole_mode(distinct.clone().map(|ordinal| ordinal.rem_euclid(bar)))?;
    let (agreeing, votes) = distinct.fold((0_usize, 0_usize), |(agreeing, votes), ordinal| {
        (
            agreeing + usize::from(ordinal.rem_euclid(bar) == phase),
            votes + 1,
        )
    });
    (2 * agreeing > votes).then_some((bar, phase))
}

/// Confirm that the globally voted 4/4 `phase` has at least one qualifying
/// 16-beat measured window. That window is 4 complete consecutive supported
/// bars. Return the starting ordinal of the qualifying window nearest the
/// track's observed source midpoint.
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
    input.boundaries.clean(input.coverage, &span)
}

fn window_downbeat_phase(window: &[(u64, GridBeat)], downbeats: &[(i64, f32)]) -> Option<usize> {
    let start_ord = window[0].1.ordinal;
    let end_ord = window[consts::CENTRAL_WINDOW_BEATS - 1].1.ordinal;
    let candidate = usize::try_from(start_ord.rem_euclid(4)).ok()?;
    let first_idx = downbeats.partition_point(|&(ord, _)| ord < start_ord);
    let end_idx = downbeats.partition_point(|&(ord, _)| ord <= end_ord);

    let mut counts = [0_usize; consts::FOUR_BEAT_BAR];
    let mut conf_sum = [0.0_f64; consts::FOUR_BEAT_BAR];
    for observations in downbeats[first_idx..end_idx].chunk_by(|a, b| a.0 == b.0) {
        let ord = observations[0].0;
        let Ok(phase) = usize::try_from(ord.rem_euclid(4)) else {
            continue;
        };
        counts[phase] += 1;
        conf_sum[phase] += observations
            .iter()
            .map(|&(_, conf)| f64::from(conf))
            .fold(0.0, f64::max);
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

    use super::{SpanBoundaries, bar_spacing, voted_bar};
    use crate::artifact::FitRegion;

    #[kithara::test]
    fn span_boundary_queries_scale_with_many_irrelevant_gaps_and_regions() {
        let gaps: Vec<_> = (0..50_000_u64).map(|i| i * 4..i * 4 + 2).collect();
        let regions: Vec<_> = (0..50_000_u64)
            .map(|i| FitRegion::new(200_000 + i * 4, 200_004 + i * 4, 1.0))
            .collect();
        let boundaries = SpanBoundaries::new(&gaps, &regions);
        let coverage = std::iter::once(400_000..500_001).collect();
        for frame in 400_000..500_000 {
            assert!(boundaries.clean(&coverage, &(frame..frame + 1)));
        }
    }

    #[kithara::test]
    fn span_boundaries_handles_unsorted_overlapping_gaps_seams_and_fragmented_coverage() {
        let unanalysed = [50..60, 20..30, 25..40, 40..45, 70..70];
        let regions = [
            FitRegion::new(0, 100, 1.0),
            FitRegion::new(100, 150, 1.0),
            FitRegion::new(160, 200, 1.0),
            FitRegion::new(190, 220, 1.0),
        ];
        let b = SpanBoundaries::new(&unanalysed, &regions);
        let cov: rangemap::RangeSet<u64> = [0..10, 12..14, 15..250].into_iter().collect();
        assert!(b.clean(&cov, &(15..20)));
        assert!(!b.clean(&cov, &(15..21)));
        assert!(!b.clean(&cov, &(42..46)));
        assert!(b.clean(&cov, &(60..75)));
        assert!(b.clean(&cov, &(90..100)));
        assert!(b.clean(&cov, &(100..110)));
        assert!(!b.clean(&cov, &(99..101)));
        assert!(!b.clean(&cov, &(149..151)));
        assert!(!b.clean(&cov, &(155..156)));
        assert!(!b.clean(&cov, &(195..196)));
        assert!(!b.clean(&cov, &(8..16)));
        assert!(b.clean(&cov, &(220..240)));
    }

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
    fn duplicate_bar_lines_do_not_change_spacing() {
        assert_eq!(
            voted_bar([0, 0, 4, 4, 8, 8, 12, 12].into_iter()),
            Some((4, 0))
        );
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
