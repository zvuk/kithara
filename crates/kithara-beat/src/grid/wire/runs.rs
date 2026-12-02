use std::{fmt, num::NonZeroU16};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, SeqAccess, Visitor},
};

use crate::{
    consts,
    grid::{GridBeat, raw::check_beat_count},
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
        let mut previous_last: Option<i64> = None;
        while let Some(run) = sequence.next_element::<BeatRun>()? {
            let BeatRun(ordinal, start, step, count) = &run;
            let total = self
                .total_beats
                .checked_add(usize::from(count.get()))
                .ok_or_else(|| A::Error::custom("wire beat count exceeds maximum"))?;
            check_beat_count(total).map_err(A::Error::custom)?;
            if previous_last.is_some_and(|previous| *ordinal <= previous) {
                return Err(A::Error::custom("beat run ordinals must strictly increase"));
            }
            previous_last = Some(validate_run::<A::Error>(*ordinal, *start, *step, *count)?);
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
    for BeatRun(ordinal, start, step, count) in runs {
        if count.get() == 1 {
            beats.push(GridBeat { at: start, ordinal });
        } else {
            for offset in 0..count.get() {
                let beat_ordinal = ordinal
                    .checked_add(i64::from(offset))
                    .ok_or_else(|| E::custom("beat run ordinal overflow"))?;
                beats.push(GridBeat {
                    at: rounded(start, step, f64::from(offset)),
                    ordinal: beat_ordinal,
                });
            }
        }
    }
    Ok(beats)
}

fn validate_run<E: Error>(
    ordinal: i64,
    start: f64,
    step: f64,
    count: NonZeroU16,
) -> Result<i64, E> {
    if !start.is_finite() {
        return Err(E::custom("beat run start must be finite"));
    }
    if count.get() == 1 {
        if step != 0.0 || step.is_sign_negative() {
            return Err(E::custom("single-beat run requires step 0.0"));
        }
        return Ok(ordinal);
    }
    if !step.is_finite() || step <= 0.0 {
        return Err(E::custom("multi-beat run requires a finite positive step"));
    }
    let span = i64::from(count.get() - 1);
    let last_ordinal = ordinal
        .checked_add(span)
        .ok_or_else(|| E::custom("beat run ordinal overflow"))?;
    let last_offset = f64::from(count.get() - 1);
    if !rounded(start, step, 0.0).is_finite() || !rounded(start, step, last_offset).is_finite() {
        return Err(E::custom("beat run timing is not representable"));
    }
    Ok(last_ordinal)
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
    if slice.len() >= 2 {
        if let Some((start, step)) = try_fit(slice, doc_step) {
            return (start, step, slice.len());
        }
        let mut best_len = 1_usize;
        let mut best_params = (slice[0].at, 0.0_f64);
        let mut lo = 2_usize;
        let mut hi = slice.len() - 1;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            if let Some((start, step)) = try_fit(&slice[..mid], doc_step) {
                best_len = mid;
                best_params = (start, step);
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        return (best_params.0, best_params.1, best_len);
    }
    (slice[0].at, 0.0, 1)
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
        num += dx * (beat.at - mean_y);
        den += dx * dx;
    }
    (num.is_finite() && den.is_finite() && den > 0.0).then_some(num / den)
}

fn fit_with_step(prefix: &[GridBeat], step: f64) -> Option<f64> {
    let (lower, upper) = start_band(prefix, step)?;
    let start = (lower + (upper - lower) * 0.5) / consts::NANOS_PER_SECOND;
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
    let nanos = ((start + offset * step) * consts::NANOS_PER_SECOND).round();
    if nanos == 0.0 {
        0.0
    } else {
        nanos / consts::NANOS_PER_SECOND
    }
}
