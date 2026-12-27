use std::{collections::BTreeSet, ops::Range};

use kithara_signal::FrameSpan;
use rangemap::RangeSet;

#[derive(Default)]
pub(crate) struct Schedule {
    barren: BTreeSet<u64>,
}

impl Schedule {
    pub(crate) fn barren(&mut self, at: u64) {
        self.barren.insert(at);
    }

    pub(crate) fn extend(&self, coverage: &RangeSet<u64>, extent: Option<u64>) -> Option<u64> {
        self.extend_from(coverage, 0..extent?)
    }

    pub(super) fn extend_from(&self, coverage: &RangeSet<u64>, range: Range<u64>) -> Option<u64> {
        let mut widest: Option<Range<u64>> = None;
        for gap in coverage.gaps(&range) {
            if self.barren.contains(&gap.start) {
                continue;
            }
            if widest
                .as_ref()
                .is_none_or(|held| gap.frames() > held.frames())
            {
                widest = Some(gap);
            }
        }
        widest.map(|gap| gap.start)
    }

    fn gap_target(
        &self,
        coverage: &RangeSet<u64>,
        extent: u64,
        window: Option<u64>,
    ) -> Option<u64> {
        let mut widest: Option<Range<u64>> = None;
        for gap in coverage.gaps(&(0..extent)) {
            if self.barren.contains(&aim(&gap, window)) {
                continue;
            }
            if widest
                .as_ref()
                .is_none_or(|held| gap.frames() > held.frames())
            {
                widest = Some(gap);
            }
        }
        widest.as_ref().map(|gap| aim(gap, window))
    }

    /// Region centres spread early work before scanning leftovers.
    pub(crate) fn next(
        &self,
        coverage: &RangeSet<u64>,
        extent: Option<u64>,
        window: Option<u64>,
    ) -> Option<u64> {
        let extent = extent?;
        let Some(window) = window.filter(|window| *window > 0) else {
            return self.gap_target(coverage, extent, None);
        };
        let identities = extent.div_ceil(window);
        let mut regions = 2;

        while regions < identities {
            for region in 0..regions {
                let identity = region_midpoint(identities, regions, region);
                if let Some(at) = self.untouched(coverage, extent, window, identity) {
                    return Some(at);
                }
            }
            regions = regions.saturating_mul(2);
        }

        (0..identities)
            .find_map(|identity| self.untouched(coverage, extent, window, identity))
            .or_else(|| self.gap_target(coverage, extent, Some(window)))
    }

    /// Continuous filters can advance only from their established source prefix.
    pub(crate) fn ordered(&self, next: u64, extent: Option<u64>) -> Option<u64> {
        (next < extent? && !self.barren.contains(&next)).then_some(next)
    }

    fn untouched(
        &self,
        coverage: &RangeSet<u64>,
        extent: u64,
        window: u64,
        identity: u64,
    ) -> Option<u64> {
        let at = identity * window;
        let frames = window.min(extent.saturating_sub(at));
        (!self.barren.contains(&at)
            && frames > 0
            && !overlaps(coverage, &(at..at.saturating_add(frames))))
        .then_some(at)
    }
}

fn region_midpoint(identities: u64, regions: u64, region: u64) -> u64 {
    let width = identities / regions;
    let wider = identities % regions;
    let start = region * width + region.min(wider);
    let count = width + u64::from(region < wider);
    start + count / 2
}

fn overlaps(coverage: &RangeSet<u64>, target: &Range<u64>) -> bool {
    coverage.overlapping(target).next().is_some()
}

fn aim(gap: &Range<u64>, window: Option<u64>) -> u64 {
    let Some(inset) = window
        .filter(|window| gap.frames() > *window)
        .map(|window| (gap.frames() - window) / 2)
    else {
        return gap.start;
    };
    gap.start.saturating_add(inset)
}

#[cfg(test)]
mod tests {
    use kithara_signal::FrameCoverage;
    use kithara_test_utils::kithara;
    use rangemap::RangeSet;

    use super::Schedule;

    mod consts {
        pub(super) const WORKER_SCHEDULE_EXTENT: u64 = 1000;
        pub(super) const WINDOW: u64 = 200;
    }

    fn coverage(runs: &[(u64, u64)]) -> RangeSet<u64> {
        let mut out = RangeSet::new();
        for (start, frames) in runs {
            out.insert(*start..start.saturating_add(*frames));
        }
        out
    }

    #[kithara::test]
    fn ordered_measurement_advances_only_its_valid_prefix() {
        let mut schedule = Schedule::default();
        assert_eq!(schedule.ordered(0, Some(1000)), Some(0));
        assert_eq!(schedule.ordered(200, Some(1000)), Some(200));
        assert_eq!(schedule.ordered(1000, Some(1000)), None);
        schedule.barren(200);
        assert_eq!(schedule.ordered(200, Some(1000)), None);
    }

    #[kithara::test]
    fn fixed_chunks_spread_by_progressive_subdivision_before_the_remainder() {
        const CHUNKS: u64 = 16;
        const WINDOW: u64 = 16;
        const EXTENT: u64 = CHUNKS * WINDOW;

        let schedule = Schedule::default();
        let mut covered = RangeSet::new();
        let mut identities = Vec::new();
        while let Some(at) = schedule.next(&covered, Some(EXTENT), Some(WINDOW)) {
            identities.push(at / WINDOW);
            covered.insert(at..at + WINDOW);
        }

        assert_eq!(&identities[..2], &[4, 12]);
        assert_eq!(&identities[2..6], &[2, 6, 10, 14]);
        assert_eq!(&identities[6..14], &[1, 3, 5, 7, 9, 11, 13, 15]);

        let mut sorted = identities.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..CHUNKS).collect::<Vec<_>>());
    }

    #[kithara::test]
    fn an_untouched_track_starts_with_the_middle_of_its_first_half() {
        let schedule = Schedule::default();
        assert_eq!(
            schedule.next(
                &RangeSet::new(),
                Some(consts::WORKER_SCHEDULE_EXTENT),
                Some(consts::WINDOW)
            ),
            Some(200),
            "the first run is chunk one, the middle of the first half"
        );
    }

    #[kithara::test]
    fn a_hole_one_run_can_close_is_taken_from_its_start() {
        let schedule = Schedule::default();
        assert_eq!(
            schedule.next(
                &coverage(&[(0, 200), (400, 600)]),
                Some(consts::WORKER_SCHEDULE_EXTENT),
                Some(consts::WINDOW)
            ),
            Some(200),
            "a run from the middle of this hole would leave its front behind"
        );
    }

    #[kithara::test]
    fn the_wider_of_two_holes_goes_first() {
        let schedule = Schedule::default();
        // Holes of 100 and 300 frames; the second one is the wider.
        let covered = coverage(&[(0, 100), (200, 200), (700, 300)]);
        assert_eq!(
            covered.gaps(&(0..consts::WORKER_SCHEDULE_EXTENT)).count(),
            2,
            "two holes to choose between"
        );
        assert_eq!(
            schedule.next(
                &covered,
                Some(consts::WORKER_SCHEDULE_EXTENT),
                Some(consts::WINDOW)
            ),
            Some(400)
        );
    }

    #[kithara::test]
    fn an_unbounded_run_is_aimed_at_the_start_of_its_gap() {
        let schedule = Schedule::default();
        assert_eq!(
            schedule.next(
                &coverage(&[(600, 400)]),
                Some(consts::WORKER_SCHEDULE_EXTENT),
                None
            ),
            Some(0),
            "a run with no window decodes to the end, so only its start matters"
        );
    }

    #[kithara::test]
    fn every_gap_closes_in_a_bounded_number_of_runs() {
        // Each choice covers the window it was aimed at, the way a run does.
        let schedule = Schedule::default();
        let mut covered = RangeSet::new();
        let mut runs = 0;

        while let Some(at) = schedule.next(
            &covered,
            Some(consts::WORKER_SCHEDULE_EXTENT),
            Some(consts::WINDOW),
        ) {
            covered.insert(at..at + consts::WINDOW);
            runs += 1;
            assert!(
                runs <= 2 * consts::WORKER_SCHEDULE_EXTENT.div_ceil(consts::WINDOW),
                "a choice that leaves the front of its gap behind never converges: {:?}",
                covered.iter().collect::<Vec<_>>()
            );
        }

        assert!(
            covered.covers(&(0..consts::WORKER_SCHEDULE_EXTENT)),
            "the track is covered, not approached: {:?}",
            covered
                .gaps(&(0..consts::WORKER_SCHEDULE_EXTENT))
                .collect::<Vec<_>>()
        );
    }

    #[kithara::test]
    fn extending_aims_at_the_front_of_the_widest_gap() {
        let schedule = Schedule::default();
        // Gaps of 200 and 300 frames.
        let covered = coverage(&[(200, 200), (700, 300)]);
        assert_eq!(
            schedule.extend(&covered, Some(consts::WORKER_SCHEDULE_EXTENT)),
            Some(400),
            "the widest gap is where a run has the most to continue"
        );
        assert_eq!(
            schedule.extend(
                &coverage(&[(200, 800)]),
                Some(consts::WORKER_SCHEDULE_EXTENT)
            ),
            Some(0),
            "a gap at the start is read through to the audio that closes it"
        );
    }

    #[kithara::test]
    fn a_covered_extent_schedules_nothing() {
        let schedule = Schedule::default();
        assert_eq!(
            schedule.next(
                &coverage(&[(0, consts::WORKER_SCHEDULE_EXTENT)]),
                Some(consts::WORKER_SCHEDULE_EXTENT),
                Some(consts::WINDOW)
            ),
            None
        );
    }

    #[kithara::test]
    fn nothing_is_scheduled_without_an_extent() {
        let schedule = Schedule::default();
        assert_eq!(
            schedule.next(&coverage(&[(0, 200)]), None, Some(consts::WINDOW)),
            None,
            "a source that reports no duration has no span to place a run in"
        );
    }

    #[kithara::test]
    fn a_position_that_added_nothing_is_not_chosen_again() {
        let mut schedule = Schedule::default();
        let covered = coverage(&[(0, 100), (200, 200), (700, 300)]);
        assert_eq!(
            schedule.next(
                &covered,
                Some(consts::WORKER_SCHEDULE_EXTENT),
                Some(consts::WINDOW)
            ),
            Some(400)
        );

        // The seek to 400 snapped back into covered audio and added nothing.
        schedule.barren(400);
        assert_eq!(
            schedule.next(
                &covered,
                Some(consts::WORKER_SCHEDULE_EXTENT),
                Some(consts::WINDOW)
            ),
            Some(450),
            "recovery may try another position, but never repeats the barren one"
        );

        schedule.barren(450);
        assert_eq!(
            schedule.next(
                &covered,
                Some(consts::WORKER_SCHEDULE_EXTENT),
                Some(consts::WINDOW)
            ),
            Some(100),
            "the next choice comes from the other uncovered range"
        );

        schedule.barren(100);
        assert_eq!(
            schedule.next(
                &covered,
                Some(consts::WORKER_SCHEDULE_EXTENT),
                Some(consts::WINDOW)
            ),
            None,
            "a pass with nowhere left to reach is finished, not spinning"
        );
    }
}
