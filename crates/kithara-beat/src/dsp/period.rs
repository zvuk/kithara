use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use kithara_dsp::{spectrum::Autocorrelation, window::centred_sums};
use num_traits::cast::ToPrimitive;

use super::{buffer::collected, consts, tempo::Tempo};

fn lag_of(hypothesis: usize) -> f32 {
    (hypothesis + 1).to_f32().unwrap_or(0.0)
}

/// Beat period in whole frames, one per [`consts::PERIOD_ACF_STEP`].
/// Empty when the curve is shorter than one periodicity window.
pub(crate) fn periods<S>(
    curve: &[f32],
    tempo: Tempo,
    pools: &PoolRegion<S>,
) -> Result<SampleBuffer, PoolError>
where
    S: HasPool<f32>,
{
    if curve.len() < consts::PERIOD_ACF_FRAME {
        return Ok(pools.get::<f32>());
    }
    let mut onsets = collected(pools, curve.len(), curve.iter().copied())?;
    adaptive_threshold(&mut onsets, consts::PERIOD_SMOOTH_HALF, pools)?;

    let weights = rayleigh_weights(tempo, pools)?;
    let mut acf = Autocorrelation::new(consts::PERIOD_ACF_LEN, pools)?;
    let mut autocorrelation = pools.get_with_len::<f32>(consts::PERIOD_ACF_FRAME)?;
    let mut saliences: Vec<SampleBuffer> = Vec::new();
    let mut start = 0;
    loop {
        let end = (start + consts::PERIOD_ACF_FRAME).min(onsets.len());
        let _ = acf.process(&onsets[start..end], &mut autocorrelation);
        let mut salience = comb(&autocorrelation, &weights, pools)?;
        adaptive_threshold(&mut salience, consts::PERIOD_SMOOTH_HALF, pools)?;
        salience[..tempo.search_floor()].fill(0.0);
        saliences.push(salience);
        if start + consts::PERIOD_ACF_FRAME > onsets.len() {
            break;
        }
        start += consts::PERIOD_ACF_STEP;
    }
    let hypotheses = track(&saliences, &weights, tempo, pools)?;
    collected(
        pools,
        hypotheses.len(),
        hypotheses
            .into_iter()
            .map(|hypothesis| hypothesis.map_or(0.0, lag_of)),
    )
}

/// Subtract a centred moving average, edges replicated, and half-wave
/// rectify: the strongest peaks survive, slow trends do not.
fn adaptive_threshold<S>(
    values: &mut [f32],
    half: usize,
    pools: &PoolRegion<S>,
) -> Result<(), PoolError>
where
    S: HasPool<f32>,
{
    if values.is_empty() {
        return Ok(());
    }
    let count = (2 * half + 1).to_f32().unwrap_or(1.0);
    let mut smoothed = pools.get_with_len::<f32>(values.len())?;
    centred_sums(values, half, 0, &mut smoothed);
    for (value, mean) in values.iter_mut().zip(smoothed.iter()) {
        *value = (*value - mean / count).max(0.0);
    }
    Ok(())
}

/// Viterbi over the salience under the Gaussian transition: the period is a
/// slowly varying process, and the tempo preference is the prior.
fn track<S>(
    saliences: &[SampleBuffer],
    weights: &[f32],
    tempo: Tempo,
    pools: &PoolRegion<S>,
) -> Result<Vec<Option<usize>>, PoolError>
where
    S: HasPool<f32>,
{
    let lags = consts::PERIOD_HYPOTHESES;
    let sigma = tempo.transition_sigma();
    let variance = 2.0 * sigma * sigma;
    let support = consts::PERIOD_TRANSITION_SUPPORT_SIGMAS * sigma;
    let mut costs = collected(
        pools,
        lags,
        saliences
            .first()
            .map(|row| {
                row.iter().zip(weights.iter()).map(|(&value, &weight)| {
                    value.max(f32::MIN_POSITIVE).ln() + weight.max(f32::MIN_POSITIVE).ln()
                })
            })
            .into_iter()
            .flatten(),
    )?;
    let mut back = vec![0usize; saliences.len() * lags];

    for (step, row) in saliences.iter().enumerate().skip(1) {
        let mut next = pools.get_with_len::<f32>(lags)?;
        next.fill(f32::NEG_INFINITY);
        for index in tempo.lags() {
            let mut best = (0usize, f32::NEG_INFINITY);
            for from in tempo.lags() {
                let gap = index.to_f32().unwrap_or(0.0) - from.to_f32().unwrap_or(0.0);
                if gap.abs() > support {
                    continue;
                }
                let score = costs[from] - gap * gap / variance;
                if score > best.1 {
                    best = (from, score);
                }
            }
            next[index] = best.1 + row[index].max(f32::MIN_POSITIVE).ln();
            back[step * lags + index] = best.0;
        }
        costs = next;
    }

    let mut index = costs
        .iter()
        .enumerate()
        .fold((0usize, f32::NEG_INFINITY), |best, (i, &v)| {
            if v > best.1 { (i, v) } else { best }
        })
        .0;
    let mut out = vec![None; saliences.len()];
    for step in (0..saliences.len()).rev() {
        out[step] = saliences[step]
            .iter()
            .any(|&value| value > 0.0)
            .then_some(index);
        index = back[step * lags + index];
    }
    Ok(out)
}

/// Comb filterbank under the tempo preference curve. Each element's width
/// grows with its harmonic and its height is normalised by that width,
/// absorbing the autocorrelation's coarser resolution at multiples.
fn comb<S>(
    autocorrelation: &[f32],
    weights: &[f32],
    pools: &PoolRegion<S>,
) -> Result<SampleBuffer, PoolError>
where
    S: HasPool<f32>,
{
    let mut out = pools.get_with_len::<f32>(consts::PERIOD_HYPOTHESES)?;
    for harmonic in 1..=consts::PERIOD_COMB_HARMONICS {
        let width = (2 * harmonic - 1).to_f32().unwrap_or(1.0);
        for offset in 0..(2 * harmonic - 1) {
            for index in consts::COMB_PERIOD_INDEX {
                let at = (index + 1) * harmonic - harmonic + offset;
                out[index] += weights[index] * autocorrelation[at] / width;
            }
        }
    }
    Ok(out)
}

fn rayleigh_weights<S>(tempo: Tempo, pools: &PoolRegion<S>) -> Result<SampleBuffer, PoolError>
where
    S: HasPool<f32>,
{
    let mode = tempo.prior_lag();
    let variance = mode * mode;
    collected(
        pools,
        consts::PERIOD_HYPOTHESES,
        (0..consts::PERIOD_HYPOTHESES).map(|index| {
            let lag = lag_of(index);
            lag / variance * (-lag * lag / (2.0 * variance)).exp()
        }),
    )
}

#[cfg(test)]
mod tests {
    use kithara_test_fixtures::unit_fixtures::{
        click_silence_half, clicks_75_20s, clicks_90_20s, clicks_120_20s, clicks_150_20s,
        clicks_change_40s,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        dsp::{frames, novelty::Novelty},
        test_pools::{pools, pools_with_budget},
    };

    fn bpm(lag: f32) -> f32 {
        60.0 / (lag * frames::frame_seconds())
    }

    fn track_bpm(pcm: &[f32]) -> SampleBuffer {
        let pools = pools();
        let curve = Novelty::new(pools.clone())
            .expect("the novelty FFT length is supported")
            .curve(pcm)
            .expect("the curve fits the region");
        periods(&curve, Tempo::default(), &pools).expect("the estimates fit the region")
    }

    /// Estimates are whole lags: the lag nearest the true period and its
    /// neighbours are correct answers, another metrical level (14 lags away
    /// at the closest) is not. A trailing estimate whose window is mostly
    /// past the audio wobbles wider, and one that has run out of clicks
    /// reports no period at all, which is not a tempo reading.
    #[kithara::test(native)]
    fn a_click_track_yields_its_own_tempo(
        clicks_120_20s: Vec<f32>,
        clicks_90_20s: Vec<f32>,
        clicks_150_20s: Vec<f32>,
    ) {
        for (want, pcm) in [
            (90.0, &clicks_90_20s),
            (120.0, &clicks_120_20s),
            (150.0, &clicks_150_20s),
        ] {
            let estimates = track_bpm(pcm);
            let mut reported: Vec<f32> =
                estimates.iter().copied().filter(|&lag| lag > 0.0).collect();
            assert!(
                reported.len() >= estimates.len() / 2,
                "20 s of clicks yields mostly real estimates"
            );
            let true_lag = 60.0 / (want * frames::frame_seconds());
            for &lag in &reported {
                assert!(
                    (lag - true_lag).abs() <= 4.0,
                    "click track at {want} BPM ({true_lag} lags) estimated as {} BPM ({lag} lags)",
                    bpm(lag),
                );
            }
            reported.sort_by(f32::total_cmp);
            let median = reported[reported.len() / 2];
            assert!(
                (median - true_lag).abs() <= 1.5,
                "click track at {want} BPM ({true_lag} lags) tracked at {} BPM ({median} lags)",
                bpm(median),
            );
        }
    }

    #[kithara::test(native)]
    fn half_and_double_tempo_are_distinguished(clicks_75_20s: Vec<f32>, clicks_150_20s: Vec<f32>) {
        let slow = track_bpm(&clicks_75_20s);
        let fast = track_bpm(&clicks_150_20s);
        let slow_lag = slow[0];
        let fast_lag = fast[0];
        assert!(
            (bpm(slow_lag) - 75.0).abs() < 2.5 && (bpm(fast_lag) - 150.0).abs() < 2.5,
            "75 BPM read as {} and 150 BPM as {}: the two levels must not collapse",
            bpm(slow_lag),
            bpm(fast_lag)
        );
    }

    /// The decoder sizes its state space from the longest period it is given
    /// and allocates against it, so a period from outside the searched range
    /// is not a wrong answer but an unbounded allocation.
    #[kithara::test(native)]
    fn every_period_stays_inside_the_searched_range(clicks_120_20s: Vec<f32>) {
        let pools = pools();
        let curve = Novelty::new(pools.clone())
            .expect("the novelty FFT length is supported")
            .curve(&clicks_120_20s)
            .expect("the curve fits the region");
        let reported =
            periods(&curve, Tempo::default(), &pools).expect("the estimates fit the region");
        assert!(!reported.is_empty(), "20 s of audio yields estimates");

        let range = 1.0..=lag_of(consts::PERIOD_HYPOTHESES - 1);
        for &period in reported.iter() {
            assert!(
                period == 0.0 || range.contains(&period),
                "period {period} left the searched range {range:?}"
            );
        }
    }

    fn tempo_change_lags(drift: f32, pcm: &[f32]) -> SampleBuffer {
        let pools = pools();
        let curve = Novelty::new(pools.clone())
            .expect("the novelty FFT length is supported")
            .curve(pcm)
            .expect("the curve fits the region");
        let tempo = Tempo::builder()
            .drift(drift)
            .build()
            .expect("a finite positive rate");
        periods(&curve, tempo, &pools).expect("the estimates fit the region")
    }

    fn split_at_seam(lags: &[f32], seam_seconds: f32) -> (Vec<f32>, Vec<f32>) {
        let step = consts::PERIOD_ACF_STEP.to_f32().unwrap_or(1.0) * frames::frame_seconds();
        let window = consts::PERIOD_ACF_FRAME.to_f32().unwrap_or(1.0) * frames::frame_seconds();
        let mut before = Vec::new();
        let mut after = Vec::new();
        for (index, &lag) in lags.iter().enumerate() {
            let opens = index.to_f32().unwrap_or(0.0) * step;
            if opens + window <= seam_seconds {
                before.push(lag);
            } else if opens >= seam_seconds {
                after.push(lag);
            }
        }
        (before, after)
    }

    #[kithara::test(native)]
    fn a_narrow_drift_holds_the_tempo_a_wide_one_follows_the_change(clicks_change_40s: Vec<f32>) {
        let seam = 20.0;
        let held = 60.0 / (100.0 * frames::frame_seconds());
        let taken = 60.0 / (140.0 * frames::frame_seconds());
        let stiff = tempo_change_lags(3.0, &clicks_change_40s);
        let loose = tempo_change_lags(30.0, &clicks_change_40s);

        for lags in [&stiff, &loose] {
            let (before, _) = split_at_seam(lags, seam);
            assert!(!before.is_empty(), "20 s of clicks yields estimates");
            for &lag in &before {
                assert!(
                    (lag - held).abs() <= 1.5,
                    "both drifts read 100 BPM before the change, one read {} BPM",
                    bpm(lag)
                );
            }
        }

        let (_, followed) = split_at_seam(&loose, seam);
        assert!(
            !followed.is_empty(),
            "the change leaves whole windows behind"
        );
        for &lag in &followed {
            assert!(
                (lag - taken).abs() <= 1.5,
                "a drift of 30 BPM per second follows the change to 140 BPM, \
                 and this estimate read {} BPM",
                bpm(lag)
            );
        }

        let (_, kept) = split_at_seam(&stiff, seam);
        for &lag in &kept {
            assert!(
                (lag - held).abs() < (lag - taken).abs(),
                "a drift of 3 BPM per second holds the tempo it had, \
                 and this estimate read {} BPM",
                bpm(lag)
            );
        }
    }

    #[kithara::test(native)]
    fn silence_has_no_period_to_report(click_silence_half: Vec<f32>) {
        let pools = pools();
        let curve = Novelty::new(pools.clone())
            .expect("the novelty FFT length is supported")
            .curve(&click_silence_half)
            .expect("the curve fits the region");
        assert!(
            periods(&curve, Tempo::default(), &pools)
                .expect("the estimates fit the region")
                .is_empty(),
            "audio shorter than a periodicity window yields nothing"
        );
    }

    /// The original construction: per centre, the in-range samples summed
    /// left to right, then the replicated head and tail products.
    fn smoothed_oracle(values: &[f32], half: usize) -> Vec<f32> {
        let Some(last) = values.len().checked_sub(1) else {
            return Vec::new();
        };
        (0..values.len())
            .map(|at| {
                (at.saturating_sub(half)..=(at + half).min(last))
                    .map(|index| values[index])
                    .sum::<f32>()
                    + values[0] * half.saturating_sub(at).to_f32().unwrap_or(0.0)
                    + values[last] * (at + half).saturating_sub(last).to_f32().unwrap_or(0.0)
            })
            .collect()
    }

    fn adaptive_threshold_oracle(values: &[f32], half: usize) -> Vec<f32> {
        let count = (2 * half + 1).to_f32().unwrap_or(1.0);
        values
            .iter()
            .zip(smoothed_oracle(values, half))
            .map(|(value, sum)| (value - sum / count).max(0.0))
            .collect()
    }

    fn bits(values: &[f32]) -> Vec<u32> {
        values.iter().map(|value| value.to_bits()).collect()
    }

    fn period_inputs(len: usize) -> Vec<(&'static str, Vec<f32>)> {
        let wobble = |index: usize| index.to_f32().unwrap_or(0.0) * 0.37;
        vec![
            ("silence", vec![0.0; len]),
            (
                "small",
                (0..len).map(|i| 1e-30 + wobble(i) * 1e-31).collect(),
            ),
            (
                "subnormal",
                (0..len)
                    .map(|i| f32::from_bits(1 + u32::try_from(i).unwrap_or(0)))
                    .collect(),
            ),
            ("large", (0..len).map(|i| 1e30 + wobble(i) * 1e24).collect()),
            (
                "cancelling",
                (0..len)
                    .map(|i| match i % 4 {
                        0 => 1e8,
                        1 => 0.3 + wobble(i),
                        2 => -1e8,
                        _ => 0.7,
                    })
                    .collect(),
            ),
        ]
    }

    #[kithara::test(native)]
    fn adaptive_threshold_sums_and_result_match_the_original_loop_bit_for_bit() {
        let pools = pools();
        for len in [0, 1, 2, 5, 17, 18, 200] {
            for half in [0, 1, consts::PERIOD_SMOOTH_HALF, 300] {
                for (name, input) in period_inputs(len) {
                    let mut sums = vec![0.0; len];
                    assert_eq!(centred_sums(&input, half, 0, &mut sums), len);
                    assert_eq!(
                        bits(&sums),
                        bits(&smoothed_oracle(&input, half)),
                        "{name} sums len {len} half {half}"
                    );

                    let mut got = input.clone();
                    adaptive_threshold(&mut got, half, &pools)
                        .expect("the scratch fits the region");
                    assert_eq!(
                        bits(&got),
                        bits(&adaptive_threshold_oracle(&input, half)),
                        "{name} result len {len} half {half}"
                    );
                }
            }
        }
    }

    #[kithara::test(native)]
    fn adaptive_threshold_of_silence_stays_silent() {
        let mut values = vec![0.0; 64];
        adaptive_threshold(&mut values, consts::PERIOD_SMOOTH_HALF, &pools())
            .expect("the scratch fits the region");
        assert!(values.iter().all(|value| value.to_bits() == 0));
    }

    #[kithara::test(native)]
    fn adaptive_threshold_reports_a_refused_scratch_and_keeps_its_input() {
        const LEN: usize = 64;
        let bytes = size_of::<f32>().checked_mul(LEN).unwrap();
        let input: Vec<f32> = (0..LEN).map(|i| i.to_f32().unwrap_or(0.0)).collect();
        let mut values = input.clone();
        assert!(matches!(
            adaptive_threshold(
                &mut values,
                consts::PERIOD_SMOOTH_HALF,
                &pools_with_budget(bytes.checked_sub(1).unwrap()),
            ),
            Err(PoolError::OverallBudgetExceeded { .. })
        ));
        assert_eq!(bits(&values), bits(&input));
    }
}
