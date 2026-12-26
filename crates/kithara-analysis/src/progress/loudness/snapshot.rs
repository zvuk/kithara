use std::collections::BTreeMap;

use kithara_signal::FrameCoverage;

use super::{local::LocalResume, resume::LoudnessResume};
use crate::{BlobError, TrackAnalysis};

impl LoudnessResume {
    /// Measured and retained frames lie in the snapshot's coverage, and every
    /// segment holds exactly the measured frames inside it.
    pub(crate) fn validate_snapshot(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        self.validate_retained_coverage(analysis)?;
        if self.sample_rate != analysis.source_sample_rate() {
            return Err(BlobError::Corrupt);
        }
        self.validate_measured_segments(analysis)?;
        self.validate_local_snapshot(analysis)?;
        self.validate_continuous_prefix(analysis)
    }

    fn validate_retained_coverage(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        let coverage = analysis.coverage();
        for span in self.retained_spans() {
            if !span.is_some_and(|span| coverage.covers(&span)) {
                return Err(BlobError::Corrupt);
            }
        }
        Ok(())
    }

    fn validate_measured_segments(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        let coverage = analysis.coverage();
        let rate = u64::from(self.sample_rate.get());
        let mut counted: BTreeMap<u64, u64> = BTreeMap::new();
        for run in &self.measured {
            if !coverage.covers(run) {
                return Err(BlobError::Corrupt);
            }
            let mut start = run.start;
            while start < run.end {
                let index = crate::artifact::weighted::segment_index(start, rate)
                    .ok_or(BlobError::Corrupt)?;
                let span = crate::artifact::weighted::segment_range(index, rate)
                    .ok_or(BlobError::Corrupt)?;
                let stop = run.end.min(span.end);
                *counted.entry(index).or_default() += stop - start;
                start = stop;
            }
        }
        let stored: BTreeMap<u64, u64> = self
            .segments
            .iter()
            .map(|(index, frames, ..)| (*index, u64::from(*frames)))
            .collect();
        if stored != counted {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    fn validate_local_snapshot(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        if let Some(local) = &self.local {
            let origin = analysis
                .media_origin()
                .and_then(|origin| crate::artifact::local::media_frame(self.sample_rate, origin));
            if local.origin != origin {
                return Err(BlobError::Corrupt);
            }
            if !self.local_coverage_valid(local, analysis, origin) {
                return Err(BlobError::Corrupt);
            }
            self.validate_local_history(local, analysis)?;
        }
        Ok(())
    }

    fn local_coverage_valid(
        &self,
        local: &LocalResume,
        analysis: &TrackAnalysis,
        origin: Option<u64>,
    ) -> bool {
        let mut runs = analysis.coverage().iter().cloned();
        match (runs.next(), runs.next(), runs.next()) {
            (None, None, None) => {
                local.next == 0
                    && self
                        .continuous
                        .as_ref()
                        .is_none_or(|state| state.cursor == 0)
            }
            (Some(run), None, None) if run.start == 0 => {
                let min_cursor = min_continuous_cursor(origin, local.next);
                run.end == local.next
                    && self
                        .continuous
                        .as_ref()
                        .is_none_or(|state| (min_cursor..=local.next).contains(&state.cursor))
            }
            (Some(run), None, None) => {
                origin.is_some_and(|frame| run.start <= frame)
                    && run.end == local.next
                    && self
                        .continuous
                        .as_ref()
                        .is_none_or(|state| state.cursor == 0)
            }
            (Some(prefix), Some(tail), None) => {
                prefix.start == 0
                    && origin.is_some_and(|frame| tail.start <= frame)
                    && prefix.end < tail.start
                    && tail.end == local.next
                    && self
                        .continuous
                        .as_ref()
                        .is_none_or(|state| state.cursor == prefix.end)
            }
            _ => false,
        }
    }

    fn validate_local_history(
        &self,
        local: &LocalResume,
        analysis: &TrackAnalysis,
    ) -> Result<(), BlobError> {
        let channels = self
            .layout
            .map_or(0, |layout| usize::from(layout.channels()));
        if channels > 0 {
            let history =
                u64::try_from(local.history.len() / channels).map_err(|_| BlobError::TooLarge)?;
            if !analysis
                .coverage()
                .covers(&(local.next - history..local.next))
            {
                return Err(BlobError::Corrupt);
            }
        }
        Ok(())
    }

    /// Continuous filter state must stand at the snapshot's measured source prefix.
    fn validate_continuous_prefix(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        if let Some(state) = &self.continuous {
            let prefix = match self.measured.as_slice() {
                [] => 0,
                [run] if run.start == 0 => run.end,
                _ => return Err(BlobError::Corrupt),
            };
            if state.cursor != prefix
                || !self.retained.is_empty()
                || !analysis.coverage().covers(&(0..state.cursor))
            {
                return Err(BlobError::Corrupt);
            }
        }
        Ok(())
    }
}

fn min_continuous_cursor(origin: Option<u64>, next: u64) -> u64 {
    match origin {
        Some(origin) if origin > 0 => 1,
        _ => next,
    }
}
