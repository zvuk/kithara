use std::{fmt, num::NonZeroU16};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, SeqAccess, Visitor},
};

use crate::{
    consts,
    grid::{
        GridBeat,
        raw::{check_beat_count, check_wire_beat},
    },
};

#[derive(Deserialize, Serialize)]
pub(super) struct BeatRun(i64, f64, f64, NonZeroU16);

pub(super) struct Runs {
    runs: Vec<BeatRun>,
    total_beats: usize,
}

impl<'de> Deserialize<'de> for Runs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A wire sequence length is not an allocation budget.
        deserializer.deserialize_seq(Self {
            runs: Vec::new(),
            total_beats: 0,
        })
    }
}

impl<'de> Visitor<'de> for Runs {
    type Value = Self;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("bounded beat runs")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut sequence: A) -> Result<Self, A::Error> {
        let mut previous_last: Option<GridBeat> = None;
        while let Some(run) = sequence.next_element::<BeatRun>()? {
            let BeatRun(_, _, _, count) = &run;
            let total = self
                .total_beats
                .checked_add(usize::from(count.get()))
                .ok_or_else(|| A::Error::custom("wire beat count exceeds maximum"))?;
            check_beat_count(total).map_err(A::Error::custom)?;
            previous_last = Some(validate_run::<A::Error>(&run, previous_last)?);
            self.runs.push(run);
            self.total_beats = total;
        }
        Ok(self)
    }
}

pub(super) fn encode(beats: &[GridBeat], bpm: f64) -> Vec<BeatRun> {
    let doc_step = positive_period(bpm);
    let mut runs: Vec<BeatRun> = Vec::new();
    let mut start_idx = 0;
    while start_idx < beats.len() {
        let mut end_idx = start_idx + 1;
        while end_idx < beats.len()
            && beats[end_idx - 1].ordinal.checked_add(1) == Some(beats[end_idx].ordinal)
        {
            end_idx += 1;
        }
        encode_contiguous(&beats[start_idx..end_idx], doc_step, &mut runs);
        start_idx = end_idx;
    }
    runs
}

pub(super) fn decode<E: Error>(runs: Runs) -> Result<Vec<GridBeat>, E> {
    let Runs { runs, total_beats } = runs;

    let mut beats: Vec<GridBeat> = Vec::with_capacity(total_beats);
    for run in runs {
        for offset in 0..run.3.get() {
            beats.push(run.point_at::<E>(offset)?);
        }
    }
    Ok(beats)
}

impl BeatRun {
    fn point_at<E: Error>(&self, offset: u16) -> Result<GridBeat, E> {
        let ordinal = self
            .0
            .checked_add(i64::from(offset))
            .ok_or_else(|| E::custom("beat run ordinal overflow"))?;
        let at = if self.3.get() == 1 {
            self.1
        } else {
            rounded(self.1, self.2, f64::from(offset))
        };
        Ok(GridBeat { at, ordinal })
    }
}

fn validate_run<E: Error>(run: &BeatRun, previous: Option<GridBeat>) -> Result<GridBeat, E> {
    let &BeatRun(ordinal, start, step, count) = run;
    if !start.is_finite() {
        return Err(E::custom("beat run start must be finite"));
    }
    if count.get() == 1 {
        if step != 0.0 || step.is_sign_negative() {
            return Err(E::custom("single-beat run requires step 0.0"));
        }
    } else if !step.is_finite() || step <= 0.0 {
        return Err(E::custom("multi-beat run requires a finite positive step"));
    }
    if ordinal.checked_add(i64::from(count.get() - 1)).is_none() {
        return Err(E::custom("beat run ordinal overflow"));
    }
    let mut last = run.point_at::<E>(0)?;
    check_wire_beat(last, previous).map_err(E::custom)?;
    for offset in 1..count.get() {
        let next = run.point_at::<E>(offset)?;
        check_wire_beat(next, Some(last)).map_err(E::custom)?;
        last = next;
    }
    Ok(last)
}

fn encode_contiguous(beats: &[GridBeat], doc_step: Option<f64>, runs: &mut Vec<BeatRun>) {
    let mut pos = 0;
    while pos < beats.len() {
        let max_len = (beats.len() - pos).min(usize::from(u16::MAX));
        let slice = &beats[pos..pos + max_len];
        let (start, step, len) = fit_prefix(slice, doc_step);
        let Some(count) = u16::try_from(len).ok().and_then(NonZeroU16::new) else {
            break;
        };
        runs.push(BeatRun(slice[0].ordinal, start, step, count));
        pos += len;
    }
}

fn fit_prefix(slice: &[GridBeat], doc_step: Option<f64>) -> (f64, f64, usize) {
    search_prefix(slice.len(), |len| try_fit(&slice[..len], doc_step))
        .map_or((slice[0].at, 0.0, 1), |(len, (start, step))| {
            (start, step, len)
        })
}

fn search_prefix(
    length: usize,
    mut fit: impl FnMut(usize) -> Option<(f64, f64)>,
) -> Option<(usize, (f64, f64))> {
    if length < 2 {
        return None;
    }
    let mut best = (2, fit(2)?);
    while best.0 < length {
        let next = best.0 + (length - best.0).min(best.0);
        if let Some(params) = fit(next) {
            best = (next, params);
            continue;
        }
        let mut lo = best.0 + 1;
        let mut hi = next - 1;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            if let Some(params) = fit(mid) {
                best = (mid, params);
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        break;
    }
    Some(best)
}

fn try_fit(prefix: &[GridBeat], doc_step: Option<f64>) -> Option<(f64, f64)> {
    let span = prefix.len().checked_sub(1)?;
    if span == 0 {
        return None;
    }
    if let Some(step) = doc_step
        && let Some(start) = fit_with_step(prefix, step)
    {
        return Some((start, step));
    }
    let span_f64 = u16::try_from(span).ok().map(f64::from)?;
    let last = prefix.last()?;
    let first = prefix.first()?;
    let end_step = (last.at - first.at) / span_f64;
    if let Some(start) = fit_with_step(prefix, end_step) {
        return Some((start, end_step));
    }
    if span >= 2
        && let Some(ols_step) = ols_slope(prefix, span_f64)
        && let Some(start) = fit_with_step(prefix, ols_step)
    {
        return Some((start, ols_step));
    }
    None
}

fn ols_slope(prefix: &[GridBeat], span_f64: f64) -> Option<f64> {
    let count_f64 = span_f64 + 1.0;
    let mean_x = span_f64 * 0.5;
    let mean_y = prefix.iter().map(|beat| beat.at).sum::<f64>() / count_f64;
    if !mean_y.is_finite() {
        return None;
    }
    let mut num = 0.0_f64;
    let mut den = 0.0_f64;
    for (index, beat) in prefix.iter().enumerate() {
        let dx = u16::try_from(index).ok().map(f64::from)? - mean_x;
        num = dx.mul_add(beat.at - mean_y, num);
        den = dx.mul_add(dx, den);
    }
    (num.is_finite() && den.is_finite() && den > 0.0).then_some(num / den)
}

fn fit_with_step(prefix: &[GridBeat], step: f64) -> Option<f64> {
    let (lower, upper) = start_band(prefix, step)?;
    let start = f64::mul_add(upper - lower, 0.5, lower) / consts::NANOS_PER_SECOND;
    (start.is_finite() && reproduces(prefix, start, step)).then_some(start)
}

/// The nanosecond starts whose rounded law lands on every beat of `prefix`.
fn start_band(prefix: &[GridBeat], step: f64) -> Option<(f64, f64)> {
    if !step.is_finite() || step <= 0.0 {
        return None;
    }
    let step_nanos = step * consts::NANOS_PER_SECOND;
    let mut band = (f64::NEG_INFINITY, f64::INFINITY);
    for (index, beat) in prefix.iter().enumerate() {
        let nanos = beat.at * consts::NANOS_PER_SECOND;
        let distance = u16::try_from(index).ok().map(f64::from)? * step_nanos;
        if !nanos.is_finite() || !distance.is_finite() {
            return None;
        }
        band = (
            band.0.max(nanos - 0.5 - distance),
            band.1.min(nanos + 0.5 - distance),
        );
        if band.0 >= band.1 {
            return None;
        }
    }
    (band.0.is_finite() && band.1.is_finite()).then_some(band)
}

fn reproduces(prefix: &[GridBeat], start: f64, step: f64) -> bool {
    prefix.iter().enumerate().all(|(index, beat)| {
        u16::try_from(index)
            .ok()
            .map(f64::from)
            .is_some_and(|offset| rounded(start, step, offset).to_bits() == beat.at.to_bits())
    })
}

fn positive_period(bpm: f64) -> Option<f64> {
    if !bpm.is_finite() || bpm <= 0.0 {
        return None;
    }
    let period = 60.0 / bpm;
    (period.is_finite() && period > 0.0).then_some(period)
}

fn rounded(start: f64, step: f64, offset: f64) -> f64 {
    let nanos = (offset.mul_add(step, start) * consts::NANOS_PER_SECOND).round();
    if nanos == 0.0 {
        0.0
    } else {
        nanos / consts::NANOS_PER_SECOND
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::search_prefix;

    #[kithara::test(native)]
    fn prefix_probe_work_is_bounded() {
        let mut unfit_work = 0;
        assert!(
            search_prefix(65_535, |len| {
                unfit_work += len;
                None
            })
            .is_none()
        );
        eprintln!("prefix_work: unfit={unfit_work}");
        assert!(
            unfit_work <= 4,
            "unrepresentable head must require constant fit work: {unfit_work}"
        );
    }

    #[kithara::test(native)]
    fn short_prefixes_bound_work_over_the_whole_wire_grid() {
        let mut remaining = 262_144_usize;
        let mut work = 0_u64;
        while remaining >= 2 {
            let (len, _) = search_prefix(remaining.min(65_535), |len| {
                work += u64::try_from(len).expect("wire prefix length");
                (len <= 2).then_some((0.0, 0.5))
            })
            .expect("two representable points");
            remaining -= len;
        }
        eprintln!("prefix_work: grid={work}");
        assert!(
            work <= 8 * 262_144,
            "short runs must not repeatedly scan the grid tail: {work}"
        );
    }
}
